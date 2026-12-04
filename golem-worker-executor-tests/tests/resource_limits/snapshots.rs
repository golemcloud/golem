use super::*;
use golem_common::model::PromiseId;
use golem_test_framework::dsl::{WorkerLogEventStream, stdout_event_matching};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use test_r::test;

#[test]
#[timeout("2m")]
async fn invocation_snapshot_precedes_account_permit_handover(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    snapshot_precedes_account_permit_handover(
        last_unique_id,
        deps,
        agent_counters,
        SnapshotPolicy::EveryNInvocation { count: 3 },
    )
    .await
}

#[test]
#[timeout("2m")]
async fn periodic_snapshot_precedes_account_permit_handover(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    snapshot_precedes_account_permit_handover(
        last_unique_id,
        deps,
        agent_counters,
        SnapshotPolicy::Periodic {
            period: Duration::from_secs(1),
        },
    )
    .await
}

async fn snapshot_precedes_account_permit_handover(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    policy: SnapshotPolicy,
) -> anyhow::Result<()> {
    let periodic_delay = match &policy {
        SnapshotPolicy::Periodic { period } => Some(*period),
        _ => None,
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit_and_overrides(
        deps,
        &context,
        1,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = policy.clone();
                config.suspend.wait_suspend_grace = Duration::from_secs(120);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_key!("SnapshotCounter", "snapshot-before-permit-handover");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    let promise = executor
        .invoke_and_await_typed::<PromiseId>(&component, &name, "create_promise", data_value!())
        .await?;
    let mut events = executor.make_worker_log_event_stream(&id).await?;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let promise = promise.clone();
        async move {
            executor
                .invoke_and_await_typed::<u32>(
                    &component,
                    &name,
                    "increment_after_promise",
                    data_value!(promise),
                )
                .await
        }
    });
    within(Duration::from_secs(5), "the promise wait", async {
        while let Some(event) = events.message().await? {
            if stdout_event_matching(&event, "snapshot counter waiting for promise\n") {
                return Ok::<_, anyhow::Error>(());
            }
        }
        anyhow::bail!("the event stream ended before the promise wait")
    })
    .await??;
    // Queue another call so the gated completion reaches the permit-yield check.
    executor
        .invoke_agent(&component, &name, "increment", data_value!())
        .await?;
    let before_completion = executor.stored_oplog(&id.agent_id).await.len();
    let contender = executor.keyed_agent_id(
        context.default_environment_id,
        &agent_key!("SnapshotCounter", "waiting-for-snapshot-owner"),
    )?;
    let mut permit = Box::pin(executor.acquire_account_concurrent_agent_permit(contender.agent_id));
    assert!(
        (&mut permit).now_or_never().is_none(),
        "the contender must wait on the active agent's only account permit"
    );
    // Time makes the snapshot due; the held contender permit proves the ordering.
    if let Some(period) = periodic_delay {
        tokio::time::sleep(period).await;
    }
    executor
        .complete_promise(&context.default_environment_id, &promise, Vec::new())
        .await?;
    let held = within(IDLE_RELEASE_TIMEOUT, "the contender's permit", permit).await?;
    // A persisted snapshot proves its guest hook ran before the permit handover. Holding the
    // permit prevents the old owner from running a late save while the test reads its oplog.
    let entries = executor.stored_oplog(&id.agent_id).await;
    assert!(
        entries[before_completion..]
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Snapshot { .. })),
        "a due snapshot must run before yielding the account permit for queued work"
    );
    drop(held);
    assert_eq!(
        within(HANDOVER_TIMEOUT, "the gated call", invocation).await???,
        1
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<u32>(&component, &name, "get", data_value!())
            .await?,
        2
    );
    Ok(())
}

use super::*;
use golem_common::model::PromiseId;
use golem_common::model::oplog::OplogEntry;
use golem_test_framework::dsl::{WorkerLogEventStream, stdout_event_matching};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use test_r::test;

const HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_RELEASE_TIMEOUT: Duration = Duration::from_secs(15);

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
    let name = agent_id!("SnapshotCounter", "snapshot-before-permit-handover");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    let promise = executor
        .invoke_and_await_agent(&component, &name, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let mut events = executor.make_worker_log_event_stream(&id).await?;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let promise = promise.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &name,
                    "increment_after_promise",
                    data_value!(promise),
                )
                .await?
                .into_typed::<u32>()
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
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
    let before_completion = executor.stored_oplog(&id).await.len();
    let contender = golem_common::model::AgentId {
        component_id: id.component_id,
        agent_id: agent_id!("SnapshotCounter", "waiting-for-snapshot-owner").to_string(),
    };
    let mut permit = Box::pin(executor.acquire_account_concurrent_agent_permit(contender));
    assert!(
        (&mut permit).now_or_never().is_none(),
        "the contender must wait on the active agent's only account permit"
    );
    // Time makes the snapshot due; the held contender permit proves the ordering.
    if let Some(period) = periodic_delay {
        tokio::time::sleep(period).await;
    }
    executor.complete_promise(&promise, Vec::new()).await?;
    let held = tokio::time::timeout(IDLE_RELEASE_TIMEOUT, permit).await?;
    // A persisted snapshot proves its guest hook ran before the permit handover. Holding the
    // permit prevents the old owner from running a late save while the test reads its oplog.
    let entries = executor.stored_oplog(&id).await;
    assert!(
        entries[before_completion..]
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Snapshot { .. })),
        "a due snapshot must run before yielding the account permit for queued work"
    );
    drop(held);
    assert_eq!(
        tokio::time::timeout(HANDOVER_TIMEOUT, invocation).await???,
        1
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &name, "get", data_value!())
            .await?
            .into_typed::<u32>()?,
        2
    );
    Ok(())
}

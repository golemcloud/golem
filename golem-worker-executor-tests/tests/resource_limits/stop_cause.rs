use super::*;
use test_r::test;

#[test]
#[timeout("2m")]
async fn deletion_cancels_initial_wait_without_acquiring_a_permit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let pressure = PermitPressure::start(
        deps,
        &context,
        agent_counters,
        agent_key!("Counter", "delete-wait-seed"),
    )
    .await?;
    let held = pressure.holder_permit().await;
    let name = agent_key!("Counter", "delete-initial-wait");
    let SuspendedTarget { id, worker } = pressure.suspended_target(&context, &name).await?;
    let executor = &pressure.executor;
    Worker::start_if_needed(worker.clone()).await?;
    assert!(worker.is_loading());
    executor.delete_worker(&id).await?;
    assert!(!worker.is_loading());
    assert!(!worker.is_loaded().await);
    drop(held);
    let permit = executor
        .acquire_account_concurrent_agent_permit(id.agent_id)
        .await;
    drop(permit);
    Ok(())
}

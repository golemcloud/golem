use super::*;
use pretty_assertions::assert_eq;
use test_r::test;

#[test]
#[timeout("2m")]
async fn deleted_handle_requires_surviving_authority_and_never_reaches_the_successor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let management = Arc::new(AtomicBool::new(false));
    let executor = start_with_overrides(deps, &context, handle_management(&management)).await?;
    let ScheduledAgents {
        component,
        server,
        target,
        starter: owner,
        ..
    } = scheduled_agents(
        &executor,
        &context,
        fixture,
        "deleted-handle-authority",
        "deleted-handle-starter",
        None,
    )
    .await?;
    let key = schedule_from(&executor, &target, &owner, 23).await?;
    let before =
        handle_operation(&executor, &target, &owner.agent_id, key, Operation::Status).await?;
    assert_eq!(
        handle_success(&before),
        Some(&success::Result::Status(
            InvocationLifecycleState::Scheduled as i32
        ))
    );
    executor.delete_worker(&target).await?;
    executor.start_agent(&component.id, server.clone()).await?;
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        let observed =
            handle_operation(&executor, &target, &owner.agent_id, key, operation).await?;
        assert!(
            is_denied(&observed),
            "the successor has no persisted starter evidence"
        );
    }
    management.store(true, Ordering::SeqCst);
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        let observed =
            handle_operation(&executor, &target, &owner.agent_id, key, operation).await?;
        assert!(
            matches!(
                handle_success(&observed),
                Some(success::Result::NotFound(_))
            ),
            "an authorized old-ID operation must not reach the successor"
        );
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    Ok(())
}

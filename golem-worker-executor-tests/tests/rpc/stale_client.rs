use super::*;
use pretty_assertions::assert_eq;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);

const KEPT_RPC_CALLS: [&str; 2] = [
    "kept_agent_rpc_invoke_and_await_result",
    "kept_agent_rpc_trigger_result",
];

/// A caller that keeps an RPC client to a counter agent it has already called once.
struct StaleClient {
    context: TestContext,
    executor: TestWorkerExecutor,
    caller_component: ComponentDto,
    target_component: ComponentDto,
    caller: ParsedAgentId,
    target: ParsedAgentId,
    caller_worker: AgentId,
    target_worker: AgentId,
}

impl StaleClient {
    async fn new(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        agent_counters: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let target_component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let caller = agent_id!("GolemHostApi", "stale-client-caller");
        let target = agent_id!("Counter", "stale-client-target");
        let caller_worker = executor
            .start_agent(&caller_component.id, caller.clone())
            .await?;
        let kept = executor
            .invoke_and_await_agent(
                &caller_component,
                &caller,
                "keep_agent_rpc",
                data_value!("Counter", "stale-client-target", "increment"),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert_eq!(kept, Ok(()));
        let target_worker =
            AgentId::from_agent_id(target_component.id, &target).map_err(anyhow::Error::msg)?;
        Ok(Self {
            context,
            executor,
            caller_component,
            target_component,
            caller,
            target,
            caller_worker,
            target_worker,
        })
    }

    /// Calls the deleted incarnation through the kept client with each RPC kind, and checks that
    /// the guest receives `NotFound` and that the caller still accepts invocations.
    async fn assert_kept_calls_are_not_found(&self) -> anyhow::Result<()> {
        for method in KEPT_RPC_CALLS {
            let result = self
                .executor
                .invoke_and_await_agent(
                    &self.caller_component,
                    &self.caller,
                    method,
                    data_value!("increment"),
                )
                .await?
                .into_typed::<Result<(), String>>()?;
            assert!(
                matches!(&result, Err(error) if error.starts_with("RpcError::NotFound(")),
                "{method} through a client of a deleted incarnation must fail as not found: {result:?}"
            );
            self.executor
                .invoke_and_await_agent(
                    &self.caller_component,
                    &self.caller,
                    "get_self_uri",
                    data_value!(),
                )
                .await?;
        }
        Ok(())
    }
}

#[test]
#[timeout("2m")]
async fn stale_rpc_client_after_target_delete_and_caller_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture =
        StaleClient::new(last_unique_id, deps, host_api_tests, agent_counters).await?;

    fixture
        .executor
        .delete_worker(&fixture.target_worker)
        .await?;
    drop(fixture.executor);
    fixture.executor = start(deps, &fixture.context).await?;

    fixture.assert_kept_calls_are_not_found().await?;
    assert!(
        fixture
            .executor
            .get_worker_metadata_opt(&fixture.target_worker)
            .await?
            .is_none(),
        "the caller's replay must not create the deleted target again"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn stale_rpc_client_loaded_after_target_recreation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = StaleClient::new(last_unique_id, deps, host_api_tests, agent_counters).await?;
    let original = fixture
        .executor
        .get_worker_metadata(&fixture.target_worker)
        .await?
        .fingerprint;

    fixture
        .executor
        .delete_worker(&fixture.target_worker)
        .await?;
    fixture
        .executor
        .start_agent(&fixture.target_component.id, fixture.target.clone())
        .await?;
    assert_ne!(
        original,
        fixture
            .executor
            .get_worker_metadata(&fixture.target_worker)
            .await?
            .fingerprint,
        "the target must be a new incarnation"
    );
    assert!(
        fixture
            .executor
            .worker_is_loaded(&OwnedAgentId::new(
                fixture.context.default_environment_id,
                &fixture.caller_worker,
            ))
            .await,
        "the stale-client check must run with the caller still loaded"
    );

    fixture.assert_kept_calls_are_not_found().await?;
    let replacement = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.target_component,
            &fixture.target,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(
        replacement, 1,
        "calls through the stale client must not run on the new incarnation"
    );
    Ok(())
}

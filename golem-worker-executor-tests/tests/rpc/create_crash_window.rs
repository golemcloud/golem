use super::*;
use golem_common::model::ScanCursor;
use golem_common::model::agent::{AgentConfigEntryDto, AgentTypeName};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::CreateRequestKind;
use golem_worker_executor::services::rpc::{Rpc, RpcDemand};
use golem_worker_executor::worker::target::ResolvedTarget;
use pretty_assertions::assert_eq;
use std::sync::atomic::AtomicBool;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

const CREATE_UNKEYED: &str = "outbound_agent_rpc_create_unkeyed_result";

/// While armed, the first `create_and_initialize` creates the agent and then never returns, so
/// the caller's `create` has a `Start` and no `End` after the agent exists.
struct CreateThenHangRpc {
    hang_after_create: Arc<AtomicBool>,
    created: Arc<tokio::sync::Notify>,
    created_ids: Arc<Mutex<Vec<AgentId>>>,
}

#[async_trait]
impl RpcDecorator for CreateThenHangRpc {
    async fn create_and_initialize(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        self_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, golem_service_base::error::worker_executor::WorkerExecutorError>
    {
        let agent_id = target.owned_agent_id.agent_id;
        let result = inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                self_caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await;
        self.created_ids.lock().unwrap().push(agent_id);
        if self.hang_after_create.swap(false, Ordering::SeqCst) {
            self.created.notify_one();
            std::future::pending::<()>().await;
        }
        result
    }
}

async fn host_api_agent_ids(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
) -> anyhow::Result<BTreeSet<AgentId>> {
    let (cursor, agents) = executor
        .get_workers_metadata(
            &component.environment_id,
            &AgentTypeName("GolemHostApi".to_string()),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    assert!(cursor.is_none());
    Ok(agents.into_iter().map(|agent| agent.agent_id).collect())
}

/// A create without a key inside an agent allocates the new agent's ID on the host. The executor
/// stops after the agent was created and before the caller's `End`. Recovery of the same call
/// must reach the agent it created, not allocate a second one, and a later call allocates a new ID.
#[test]
#[timeout("2m")]
async fn guest_create_without_a_key_reaches_the_same_agent_after_a_crash_before_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let hang = Arc::new(CreateThenHangRpc {
        hang_after_create: Arc::new(AtomicBool::new(true)),
        created: Arc::new(tokio::sync::Notify::new()),
        created_ids: Arc::new(Mutex::new(Vec::new())),
    });
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(hang.clone().wrap_rpc()),
        ..Default::default()
    };
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, host_api_tests, overrides).await?;
    let caller_key = agent_key!("GolemHostApi", "create-crash-caller");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    let create_unkeyed = || data_value!("GolemHostApi", "unkeyed-child");

    // The first call creates the child, then hangs before the caller's `End`.
    let invocation = executor.spawn_invoke_and_await_with_key(
        &component,
        &caller_key,
        &key,
        CREATE_UNKEYED,
        create_unkeyed(),
    );
    within(
        SETTLE_TIMEOUT,
        "the child to be created",
        hang.created.notified(),
    )
    .await?;
    let child = hang.created_ids.lock().unwrap()[0];
    assert_ne!(child, caller.agent_id);
    assert_eq!(
        host_api_agent_ids(&executor, &component).await?,
        BTreeSet::from([caller.agent_id, child])
    );
    let executor = executor
        .abort_and_restart(invocation, Teardown::Shutdown)
        .await?;

    // Recovery of the same call reaches the child it created.
    let recovered = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller_key,
            &key,
            CREATE_UNKEYED,
            create_unkeyed(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(recovered, Ok(child.as_uuid().to_string()));
    assert_eq!(
        host_api_agent_ids(&executor, &component).await?,
        BTreeSet::from([caller.agent_id, child]),
        "recovery must not create a second agent"
    );

    // The child has one unkeyed create. It keeps the root caller of the invocation, here
    // anonymous, as the original caller, and has the creating agent as the immediate caller.
    let child_oplog = executor.stored_oplog(&child).await;
    let creates = child_oplog.create_requests();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].kind, CreateRequestKind::Unkeyed);
    assert_eq!(
        creates[0].caller,
        agent_caller(
            callers::anonymous(),
            caller.agent_id,
            caller_key.agent_type.clone(),
            executor.get_worker_metadata(&caller).await?.fingerprint,
            caller.environment_id,
        )
    );

    // A new call allocates a new agent.
    let fresh = executor
        .invoke_and_await_agent(&component, &caller_key, CREATE_UNKEYED, create_unkeyed())
        .await?
        .into_typed::<Result<String, String>>()?
        .map_err(|error| anyhow::anyhow!(error))?;
    assert_ne!(fresh, child.as_uuid().to_string());
    let after = host_api_agent_ids(&executor, &component).await?;
    assert_eq!(after.len(), 3, "a new call creates a new agent: {after:?}");
    assert!(after.iter().any(|id| id.as_uuid().to_string() == fresh));
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

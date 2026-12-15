use super::*;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, InvocationFreshnessDisposition, InvocationRejectionReason,
};
use golem_common::model::AgentFingerprint;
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
    /// the guest receives `NotFound` and that the same caller incarnation still accepts
    /// invocations.
    async fn assert_kept_calls_are_not_found(&self) -> anyhow::Result<()> {
        for method in KEPT_RPC_CALLS {
            let caller_fingerprint = self
                .executor
                .get_worker_metadata(&self.caller_worker)
                .await?
                .fingerprint;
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
            assert_eq!(
                self.executor
                    .get_worker_metadata(&self.caller_worker)
                    .await?
                    .fingerprint,
                caller_fingerprint,
                "{method} must leave the caller usable as the same incarnation, not a recreated one"
            );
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

/// How long a test waits for a scheduled invocation to run.
const SCHEDULED_RUN_TIMEOUT: Duration = Duration::from_secs(10);

/// The invocation-session starts that can name an incarnation.
#[derive(Clone, Copy, Debug)]
enum SessionCall {
    Await,
    Trigger,
    ScheduleAt,
}

const SESSION_CALLS: [SessionCall; 3] = [
    SessionCall::Await,
    SessionCall::Trigger,
    SessionCall::ScheduleAt,
];

/// A counter agent that a caller reaches through the executor's invocation session, the ingress
/// that worker-service forwards a remote RPC call to.
struct SessionCallee {
    _context: TestContext,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    target: ParsedAgentId,
    target_worker: AgentId,
}

impl SessionCallee {
    async fn new(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        agent_counters: &PrecompiledComponent,
        name: &str,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let target = agent_id!("Counter", name);
        let target_worker = executor.start_agent(&component.id, target.clone()).await?;
        Ok(Self {
            _context: context,
            executor,
            component,
            target,
            target_worker,
        })
    }

    async fn fingerprint(&self) -> anyhow::Result<AgentFingerprint> {
        Ok(self
            .executor
            .get_worker_metadata(&self.target_worker)
            .await?
            .fingerprint)
    }

    async fn recreate(&self) -> anyhow::Result<()> {
        self.executor.delete_worker(&self.target_worker).await?;
        self.executor
            .start_agent(&self.component.id, self.target.clone())
            .await?;
        Ok(())
    }

    async fn count(&self) -> anyhow::Result<u32> {
        self.executor
            .invoke_and_await_agent(&self.component, &self.target, "count", data_value!())
            .await?
            .into_typed::<u32>()
    }

    async fn call(
        &self,
        call: SessionCall,
        method: &str,
        fingerprint: AgentFingerprint,
    ) -> anyhow::Result<()> {
        session_call(
            &self.executor,
            &self.component,
            &self.target_worker,
            call,
            method,
            fingerprint,
            IdempotencyKey::fresh(),
        )
        .await
    }

    /// Checks that every session start with `fingerprint` is refused as not found, also when it
    /// names a method that the component does not have.
    async fn assert_calls_are_not_found(
        &self,
        fingerprint: AgentFingerprint,
    ) -> anyhow::Result<()> {
        for call in SESSION_CALLS {
            for method in ["increment", "no_such_method"] {
                assert_rejected(
                    self.call(call, method, fingerprint).await,
                    InvocationRejectionReason::NotFound,
                    &format!("{call:?} {method} with a stale fingerprint"),
                );
            }
        }
        Ok(())
    }
}

async fn session_call(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &AgentId,
    call: SessionCall,
    method: &str,
    fingerprint: AgentFingerprint,
    idempotency_key: IdempotencyKey,
) -> anyhow::Result<()> {
    let (_, input) = data_value!().into_parts();
    let (mode, schedule_at) = match call {
        SessionCall::Await => (AgentInvocationMode::Await, None),
        SessionCall::Trigger => (AgentInvocationMode::Schedule, None),
        SessionCall::ScheduleAt => (
            AgentInvocationMode::Schedule,
            Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
        ),
    };
    executor
        .invoke_agent_session(InvocationStart {
            agent_id: Some(agent_id.clone().into()),
            method_name: Some(method.to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            mode: mode as i32,
            schedule_at,
            idempotency_key: Some(idempotency_key.into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            context: None,
            principal: None,
            freshness_disposition: InvocationFreshnessDisposition::MayExist as i32,
            config: Vec::new(),
            attempt_id: None,
            expected_callee_fingerprint: Some(fingerprint.0.into()),
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            external_tool: None,
        })
        .await?;
    Ok(())
}

fn assert_rejected(result: anyhow::Result<()>, reason: InvocationRejectionReason, what: &str) {
    let error = match result {
        Ok(()) => panic!("{what} must be rejected as {}", reason.as_str_name()),
        Err(error) => error.to_string(),
    };
    assert!(
        error.starts_with(&format!(
            "Agent invocation rejected ({}):",
            reason.as_str_name()
        )),
        "{what} must be rejected as {}: {error}",
        reason.as_str_name()
    );
}

#[test]
#[timeout("2m")]
async fn session_call_to_a_deleted_incarnation_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let callee =
        SessionCallee::new(last_unique_id, deps, agent_counters, "session-deleted").await?;
    let deleted = callee.fingerprint().await?;
    callee.executor.delete_worker(&callee.target_worker).await?;

    callee.assert_calls_are_not_found(deleted).await?;
    assert!(
        callee
            .executor
            .get_worker_metadata_opt(&callee.target_worker)
            .await?
            .is_none(),
        "a call to a deleted incarnation must not create the agent again"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn session_call_to_a_replaced_incarnation_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let callee =
        SessionCallee::new(last_unique_id, deps, agent_counters, "session-replaced").await?;
    let replaced = callee.fingerprint().await?;
    callee.recreate().await?;
    let replacement = callee.fingerprint().await?;
    assert_ne!(
        replaced, replacement,
        "the target must be a new incarnation"
    );

    callee.assert_calls_are_not_found(replaced).await?;
    assert_eq!(
        callee.fingerprint().await?,
        replacement,
        "a call to a replaced incarnation must leave the new incarnation in place"
    );
    assert_eq!(
        callee.count().await?,
        0,
        "the new incarnation must not run calls that named the replaced one"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn session_call_to_the_current_incarnation_runs_there(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let callee =
        SessionCallee::new(last_unique_id, deps, agent_counters, "session-current").await?;
    let current = callee.fingerprint().await?;

    for call in SESSION_CALLS {
        assert_rejected(
            callee.call(call, "no_such_method", current).await,
            InvocationRejectionReason::Validation,
            &format!("{call:?} of a missing method on the named incarnation"),
        );
    }
    callee
        .call(SessionCall::Await, "increment", current)
        .await?;
    callee
        .call(SessionCall::Trigger, "increment", current)
        .await?;
    assert_eq!(
        callee.count().await?,
        2,
        "invoke-and-await and trigger must run on the named incarnation"
    );

    callee
        .call(SessionCall::ScheduleAt, "increment", current)
        .await?;
    tokio::time::timeout(SCHEDULED_RUN_TIMEOUT, async {
        while callee.count().await? != 3 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("the scheduled call did not run on the named incarnation"))??;
    assert_eq!(callee.fingerprint().await?, current);
    Ok(())
}

#[test]
#[timeout("2m")]
async fn scheduled_ephemeral_session_call_cannot_name_an_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let key = IdempotencyKey::fresh();
    let ephemeral = agent_id!("EphemeralCounter", "session-ephemeral")
        .with_ephemeral_invocation_phantom(&key)
        .map_err(anyhow::Error::msg)?;
    let ephemeral_worker =
        AgentId::from_agent_id(component.id, &ephemeral).map_err(anyhow::Error::msg)?;

    assert_rejected(
        session_call(
            &executor,
            &component,
            &ephemeral_worker,
            SessionCall::ScheduleAt,
            "increment",
            AgentFingerprint(uuid::Uuid::new_v4()),
            key,
        )
        .await,
        InvocationRejectionReason::NotFound,
        "a scheduled ephemeral call that names an incarnation",
    );
    assert!(
        executor
            .get_worker_metadata_opt(&ephemeral_worker)
            .await?
            .is_none(),
        "a refused scheduled ephemeral call must not create its target"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn scheduled_ephemeral_session_call_to_an_existing_incarnation_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let key = IdempotencyKey::fresh();
    let logical = agent_id!("EphemeralCounter", "session-ephemeral-existing");
    executor
        .invoke_and_await_agent_with_key(&component, &logical, &key, "increment", data_value!())
        .await?;
    let ephemeral = logical
        .with_ephemeral_invocation_phantom(&key)
        .map_err(anyhow::Error::msg)?;
    let ephemeral_worker =
        AgentId::from_agent_id(component.id, &ephemeral).map_err(anyhow::Error::msg)?;
    let existing = executor
        .get_worker_metadata(&ephemeral_worker)
        .await?
        .fingerprint;

    assert_rejected(
        session_call(
            &executor,
            &component,
            &ephemeral_worker,
            SessionCall::ScheduleAt,
            "increment",
            existing,
            key,
        )
        .await,
        InvocationRejectionReason::Validation,
        "a scheduled ephemeral call that names its existing incarnation",
    );
    let after = executor.get_worker_metadata(&ephemeral_worker).await?;
    assert_eq!(after.fingerprint, existing);
    assert_eq!(
        after.pending_invocation_count, 0,
        "a refused scheduled ephemeral call must not queue work"
    );
    Ok(())
}

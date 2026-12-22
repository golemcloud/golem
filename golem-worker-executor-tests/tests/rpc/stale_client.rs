use super::*;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, InvocationFreshnessDisposition, InvocationRejectionReason,
};
use golem_common::model::AgentFingerprint;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentError, AgentMode};
use golem_common::model::application::ApplicationId;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{OplogEntry, OplogPayload};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor::services::golem_config::GolemConfig;
use golem_worker_executor::services::rpc::Rpc;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageError, KeyValueStorageNamespace,
};
use golem_worker_executor::worker::{WorkerDeletionHook, WorkerDeletionStage};
use pretty_assertions::assert_eq;
use std::sync::atomic::AtomicBool;
use std::sync::{Once, OnceLock};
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
        Self::new_with(
            last_unique_id,
            deps,
            host_api_tests,
            agent_counters,
            "stale-client-target",
            TestExecutorOverrides::default(),
        )
        .await
    }

    async fn new_with(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        agent_counters: &PrecompiledComponent,
        target_name: &str,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let target_component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let caller = agent_id!("GolemHostApi", "stale-client-caller");
        let target = agent_id!("Counter", target_name);
        let caller_worker = executor
            .start_agent(&caller_component.id, caller.clone())
            .await?;
        let kept = executor
            .invoke_and_await_agent(
                &caller_component,
                &caller,
                "keep_agent_rpc",
                data_value!("Counter", target_name, "increment"),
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
    /// A schedule an hour ahead, which stays queued in the scheduler.
    ScheduleLater,
    Lookup,
}

/// The starts that run a method.
const SESSION_CALLS: [SessionCall; 3] = [
    SessionCall::Await,
    SessionCall::Trigger,
    SessionCall::ScheduleAt,
];

/// Every start that can name an incarnation, including the lookup of an invocation result.
const PINNED_SESSION_CALLS: [SessionCall; 4] = [
    SessionCall::Await,
    SessionCall::Trigger,
    SessionCall::ScheduleAt,
    SessionCall::Lookup,
];

/// A counter agent that a caller reaches through the executor's invocation session, the ingress
/// that worker-service forwards a remote RPC call to.
struct SessionCallee {
    context: TestContext,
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
            context,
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
        for call in PINNED_SESSION_CALLS {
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
    let (method_name, input) = match call {
        SessionCall::Lookup => (None, None),
        _ => (
            Some(method.to_string()),
            Some(input.try_into().map_err(anyhow::Error::msg)?),
        ),
    };
    let (mode, schedule_at) = match call {
        SessionCall::Await => (AgentInvocationMode::Await, None),
        SessionCall::Lookup => (AgentInvocationMode::Lookup, None),
        SessionCall::Trigger => (AgentInvocationMode::Schedule, None),
        SessionCall::ScheduleAt => (
            AgentInvocationMode::Schedule,
            Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
        ),
        SessionCall::ScheduleLater => (
            AgentInvocationMode::Schedule,
            Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp() + 3600,
                nanos: 0,
            }),
        ),
    };
    executor
        .invoke_agent_session(InvocationStart {
            agent_id: Some(agent_id.clone().into()),
            method_name,
            input,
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

/// How the deletion of a failed target runs while a start that names it reads its last error.
#[derive(Clone, Copy)]
enum DeletionDuringLastErrorRead {
    /// The deletion finishes and a new incarnation replaces the deleted one.
    Replaced,
    /// The deletion has retired the generation and is held at its oplog delete, before it
    /// removes the durable state.
    HeldBeforeRemoval,
}

/// Fails the target `name`, holds a start that names the failed incarnation while it reads the
/// last error, runs the deletion of the target as `deletion` says, and returns the start's answer.
async fn start_naming_a_failed_incarnation_during_its_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    name: &str,
    deletion: DeletionDuringLastErrorRead,
) -> anyhow::Result<anyhow::Result<()>> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target = agent_id!("GolemHostApi", name);
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let failed = executor
        .invoke_and_await_agent(
            &component,
            &target,
            "fail_with_custom_max_retries",
            data_value!(0u64),
        )
        .await;
    assert!(failed.is_err(), "the target must fail: {failed:?}");
    let failed_fingerprint = executor
        .get_worker_metadata(&target_worker)
        .await?
        .fingerprint;
    let owned = OwnedAgentId::new(context.default_environment_id, &target_worker);

    let (read_entered, release_read) = executor.gate_next_last_error_read(&owned);
    let call = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let target_worker = target_worker.clone();
        async move {
            session_call(
                &executor,
                &component,
                &target_worker,
                SessionCall::Await,
                "get_self_uri",
                failed_fingerprint,
                IdempotencyKey::fresh(),
            )
            .await
        }
    });
    tokio::time::timeout(RACE_STEP_TIMEOUT, read_entered)
        .await
        .map_err(|_| anyhow::anyhow!("the start did not read the last error"))??;

    let mut held = None;
    match deletion {
        DeletionDuringLastErrorRead::Replaced => {
            executor.delete_worker(&target_worker).await?;
            executor.start_agent(&component.id, target.clone()).await?;
            let replacement = executor
                .get_worker_metadata(&target_worker)
                .await?
                .fingerprint;
            assert_ne!(
                failed_fingerprint, replacement,
                "the target must be a new incarnation"
            );
        }
        DeletionDuringLastErrorRead::HeldBeforeRemoval => {
            let (delete_entered, release_delete) =
                executor.gate_next_oplog_delete(&owned, AgentMode::Durable);
            let deleting = tokio::spawn({
                let executor = executor.clone();
                let target_worker = target_worker.clone();
                async move { executor.delete_worker(&target_worker).await }
            });
            tokio::time::timeout(RACE_STEP_TIMEOUT, delete_entered)
                .await
                .map_err(|_| anyhow::anyhow!("the deletion did not reach the oplog delete"))??;
            held = Some((release_delete, deleting));
        }
    }
    let _ = release_read.send(());

    let result = tokio::time::timeout(RACE_STEP_TIMEOUT, call)
        .await
        .map_err(|_| anyhow::anyhow!("the start did not finish"))??;
    if let Some((release_delete, deleting)) = held {
        let _ = release_delete.send(());
        tokio::time::timeout(RACE_STEP_TIMEOUT, deleting)
            .await
            .map_err(|_| anyhow::anyhow!("the deletion did not finish"))???;
    }
    Ok(result)
}

/// A start that names a failed incarnation reads that incarnation's last error to answer. When
/// the incarnation is deleted and replaced while the read runs, the start is refused as not
/// found, and the answer never comes from the replacement.
#[test]
#[timeout("2m")]
async fn failure_of_a_named_incarnation_replaced_during_the_read_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = start_naming_a_failed_incarnation_during_its_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        "session-failed-replaced",
        DeletionDuringLastErrorRead::Replaced,
    )
    .await?;
    assert_rejected(
        result,
        InvocationRejectionReason::NotFound,
        "an Await start that names the failed incarnation",
    );
    Ok(())
}

/// A deletion that retired the named failed incarnation while the start read its last error, but
/// has not removed its durable state yet, can still fail and leave the agent in place. The start
/// gets the deletion refusal, not not found and not the failure details.
#[test]
#[timeout("2m")]
async fn failure_of_a_named_incarnation_retired_during_the_read_gets_the_deletion_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let result = start_naming_a_failed_incarnation_during_its_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        "session-failed-deleting",
        DeletionDuringLastErrorRead::HeldBeforeRemoval,
    )
    .await?;
    let what = "an Await start that names the failed incarnation being deleted";
    let answer = format!("{result:?}");
    assert!(
        answer.contains("being deleted"),
        "{what} must get the deletion refusal: {answer}"
    );
    assert_rejected(result, InvocationRejectionReason::Validation, what);
    Ok(())
}

/// A start that names an incarnation is refused once that incarnation is deleted, while its
/// replacement is resident, and after a restart leaves the replacement cold.
#[test]
#[timeout("2m")]
async fn expected_fingerprint_admits_only_the_named_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut callee =
        SessionCallee::new(last_unique_id, deps, agent_counters, "named-incarnation").await?;
    let first = callee.fingerprint().await?;

    callee.executor.delete_worker(&callee.target_worker).await?;
    callee.assert_calls_are_not_found(first).await?;
    assert!(
        callee
            .executor
            .get_worker_metadata_opt(&callee.target_worker)
            .await?
            .is_none(),
        "a refused call must not create the agent"
    );

    callee
        .executor
        .start_agent(&callee.component.id, callee.target.clone())
        .await?;
    let second = callee.fingerprint().await?;
    assert_ne!(first, second, "the target must be a new incarnation");
    // The new incarnation is resident, so the guard compares a worker that is already resolved.
    callee.assert_calls_are_not_found(first).await?;

    drop(callee.executor);
    callee.executor = start(deps, &callee.context).await?;
    // After a restart the agent is cold, so the guard compares the metadata it loads.
    callee.assert_calls_are_not_found(first).await?;

    let metadata = callee
        .executor
        .get_worker_metadata(&callee.target_worker)
        .await?;
    assert_eq!(metadata.fingerprint, second);
    assert_eq!(
        metadata.pending_invocation_count, 0,
        "a refused call must not enqueue or schedule an invocation"
    );
    assert_eq!(
        callee.count().await?,
        0,
        "no refused call ran on the new incarnation"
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

/// How long the deletion race waits for the held call or the deletion to reach its gate, and for
/// each of them to finish after its release.
const RACE_STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// The prefix of the targets of the deletion race; panics that name such a target are recorded.
const RACE_TARGET_PREFIX: &str = "stale-race-target-";

static RACE_PANICS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

/// Records the panics that name a deletion-race target. The executor is built with
/// `panic = "abort"`, so a panic that the unwinding test harness contains in a spawned task
/// aborts a production executor.
fn watch_race_panics() {
    static INSTALL: Once = Once::new();
    RACE_PANICS.get_or_init(|| Mutex::new(Vec::new()));
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let message = info.to_string();
            if message.contains(RACE_TARGET_PREFIX)
                && let Some(panics) = RACE_PANICS.get()
                && let Ok(mut panics) = panics.lock()
            {
                panics.push(message);
            }
            previous(info);
        }));
    });
}

fn race_panics_naming(target_name: &str) -> Vec<String> {
    let quoted = format!("\"{target_name}\"");
    RACE_PANICS
        .get()
        .map(|panics| {
            panics
                .lock()
                .unwrap()
                .iter()
                .filter(|message| message.contains(&quoted))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Holds the first forced-revision metadata lookup of the target component once it is armed. A
/// pinned RPC call makes that lookup after it acquired the target incarnation.
struct RaceGate {
    target: Mutex<Option<ComponentId>>,
    armed: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

struct GatedMetadata {
    inner: Arc<dyn ComponentService>,
    gate: Arc<RaceGate>,
}

#[async_trait]
impl ComponentService for GatedMetadata {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        self.inner
            .get(engine, component_id, component_revision)
            .await
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        let is_target = *self.gate.target.lock().unwrap() == Some(component_id);
        if is_target && forced_revision.is_some() && self.gate.armed.swap(false, Ordering::AcqRel) {
            self.gate.entered.add_permits(1);
            self.gate.release.acquire().await.unwrap().forget();
        }
        self.inner.get_metadata(component_id, forced_revision).await
    }

    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: EnvironmentId,
        resolving_application: ApplicationId,
        resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        self.inner
            .resolve_component(
                component_reference,
                resolving_environment,
                resolving_application,
                resolving_account,
            )
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        self.inner.all_cached_metadata().await
    }

    async fn invalidate_current_deployed_metadata(&self) {
        self.inner.invalidate_current_deployed_metadata().await;
    }

    async fn invalidate_current_deployed_metadata_for_environment(
        &self,
        environment_id: EnvironmentId,
    ) {
        self.inner
            .invalidate_current_deployed_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all_metadata_for_environment(&self, environment_id: EnvironmentId) {
        self.inner
            .invalidate_all_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all(&self) {
        self.inner.invalidate_all().await;
    }
}

/// Holds the deletion of `target` once, before `stage`.
struct GateBeforeStage {
    target: OwnedAgentId,
    stage: WorkerDeletionStage,
    gated: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[async_trait]
impl WorkerDeletionHook for GateBeforeStage {
    async fn before_stage(
        &self,
        owned_agent_id: &OwnedAgentId,
        stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        if owned_agent_id == &self.target
            && stage == self.stage
            && !self.gated.swap(true, Ordering::AcqRel)
        {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        Ok(())
    }
}

struct RaceAnswers {
    /// The guest's answer, or the failure of the caller's invocation.
    result: anyhow::Result<Result<(), String>>,
    /// Panics that name the target.
    panics: Vec<String>,
}

/// Calls the target through the kept client with `method`, holds the call after it acquired the
/// target, and lets the deletion of the target remove its durable state and stop its state actor
/// before the call goes on. The deletion is held before `CacheRemoved`, so the call still finds
/// the deleted generation in the cache.
async fn kept_call_racing_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    agent_counters: &PrecompiledComponent,
    method: &str,
    target_name: &str,
) -> anyhow::Result<RaceAnswers> {
    watch_race_panics();
    let gate = Arc::new(RaceGate {
        target: Mutex::new(None),
        armed: AtomicBool::new(false),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let fixture = StaleClient::new_with(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        target_name,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new({
                let gate = gate.clone();
                move |inner| {
                    Arc::new(GatedMetadata {
                        inner,
                        gate: gate.clone(),
                    })
                }
            })),
            ..Default::default()
        },
    )
    .await?;

    *gate.target.lock().unwrap() = Some(fixture.target_component.id);
    gate.armed.store(true, Ordering::Release);
    let call = tokio::spawn({
        let executor = fixture.executor.clone();
        let caller_component = fixture.caller_component.clone();
        let caller = fixture.caller.clone();
        let method = method.to_string();
        async move {
            executor
                .invoke_and_await_agent(
                    &caller_component,
                    &caller,
                    &method,
                    data_value!("increment"),
                )
                .await?
                .into_typed::<Result<(), String>>()
        }
    });
    tokio::time::timeout(RACE_STEP_TIMEOUT, gate.entered.acquire())
        .await
        .map_err(|_| anyhow::anyhow!("{method} did not reach the metadata gate"))??
        .forget();

    let hook = Arc::new(GateBeforeStage::new(
        OwnedAgentId::new(
            fixture.context.default_environment_id,
            &fixture.target_worker,
        ),
        WorkerDeletionStage::CacheRemoved,
    ));
    fixture.executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = fixture.executor.clone();
        let target_worker = fixture.target_worker.clone();
        async move { executor.delete_worker(&target_worker).await }
    });
    tokio::time::timeout(RACE_STEP_TIMEOUT, hook.entered.acquire())
        .await
        .map_err(|_| anyhow::anyhow!("the deletion did not reach CacheRemoved"))??
        .forget();

    gate.release.add_permits(1);
    let result = match tokio::time::timeout(RACE_STEP_TIMEOUT, call).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(anyhow::anyhow!("the caller task failed: {error}")),
        Err(_) => Err(anyhow::anyhow!(
            "{method} did not finish while the deletion was held"
        )),
    };
    hook.release.add_permits(1);
    let _ = tokio::time::timeout(RACE_STEP_TIMEOUT, deleting).await;

    Ok(RaceAnswers {
        result,
        panics: race_panics_naming(target_name),
    })
}

#[test]
#[timeout("4m")]
async fn kept_handle_call_overtaken_by_the_deletion_is_not_found_without_a_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for (index, method) in KEPT_RPC_CALLS.iter().enumerate() {
        let answers = kept_call_racing_deletion(
            last_unique_id,
            deps,
            host_api_tests,
            agent_counters,
            method,
            &format!("{RACE_TARGET_PREFIX}{index}"),
        )
        .await;
        match answers {
            Ok(RaceAnswers {
                result: Ok(Err(error)),
                panics,
            }) if error.starts_with("RpcError::NotFound(") && panics.is_empty() => {}
            Ok(RaceAnswers { result, panics }) => failures.push(format!(
                "{method}: result {result:?}, panics naming the target: {panics:#?}"
            )),
            Err(error) => failures.push(format!("{method}: {error:?}")),
        }
    }
    assert!(
        failures.is_empty(),
        "a kept call that the deletion overtakes after it acquired the target must fail as not \
         found without a panic, which aborts an executor built with panic = \"abort\": \
         {failures:#?}"
    );
    Ok(())
}

// A kept call while the deletion of its target is held. Before `CacheRemoved` the deletion has
// removed the durable state and stopped the state actor of the generation that the cache still
// holds, so the pinned call fails as not found. Before `DurableStateRemoved` a running deletion
// answers the deletion refusal. A deletion that fails after it stopped the state actor leaves the
// generation cached; the call gets the same refusal. No call panics on the stopped state actor.

/// How long a kept call or a session start waits for its answer while a deletion is held.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

impl GateBeforeStage {
    fn new(target: OwnedAgentId, stage: WorkerDeletionStage) -> Self {
        Self {
            target,
            stage,
            gated: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        }
    }

    async fn wait_until_gated(&self) -> anyhow::Result<()> {
        tokio::time::timeout(RACE_STEP_TIMEOUT, self.entered.acquire())
            .await
            .map_err(|_| anyhow::anyhow!("the deletion did not reach {:?}", self.stage))??
            .forget();
        Ok(())
    }

    fn release(&self) {
        self.release.add_permits(1);
    }
}

fn fault_injecting_key_value_storage(faults: &KeyValueStorageFaults) -> TestExecutorOverrides {
    TestExecutorOverrides {
        wrap_key_value_storage: Some(Arc::new({
            let faults = faults.clone();
            move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
        })),
        ..TestExecutorOverrides::default()
    }
}

/// Starts deleting `worker`, holds the deletion once it reaches the durable state, makes the next
/// key-value removal fail and releases it, so the deletion fails after it stopped the runtime and
/// the state actor, before it deletes the oplog.
async fn fail_deletion_at_durable_state(
    executor: &TestWorkerExecutor,
    faults: &KeyValueStorageFaults,
    worker: &OwnedAgentId,
) -> anyhow::Result<()> {
    let hook = Arc::new(GateBeforeStage::new(
        worker.clone(),
        WorkerDeletionStage::DurableStateRemoved,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let worker = worker.agent_id.clone();
        async move { executor.delete_worker(&worker).await }
    });
    hook.wait_until_gated().await?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: removal fails".to_string()),
    );
    hook.release();
    let deleted = tokio::time::timeout(RACE_STEP_TIMEOUT, deleting)
        .await
        .map_err(|_| anyhow::anyhow!("the failed deletion did not finish"))??;
    assert!(
        deleted.is_err(),
        "the injected removal failure must fail the deletion"
    );
    Ok(())
}

struct GatedDeletionAnswers {
    /// Each kept call and the guest's answer to it.
    calls: Vec<(String, Result<(), String>)>,
    /// Panics that name the target.
    panics: Vec<String>,
}

/// Calls the target through the kept client with each RPC kind while its deletion is held before
/// `stage`. With `fail_removal`, the deletion fails at the removal of the durable state instead.
async fn kept_calls_during_gated_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    agent_counters: &PrecompiledComponent,
    stage: WorkerDeletionStage,
    fail_removal: bool,
    suffix: &str,
) -> anyhow::Result<GatedDeletionAnswers> {
    watch_race_panics();
    let target_name = format!("{RACE_TARGET_PREFIX}gated-{suffix}");
    let faults = KeyValueStorageFaults::default();
    let fixture = StaleClient::new_with(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        &target_name,
        fault_injecting_key_value_storage(&faults),
    )
    .await?;
    let target = OwnedAgentId::new(
        fixture.context.default_environment_id,
        &fixture.target_worker,
    );

    let mut deleting = None;
    if fail_removal {
        fail_deletion_at_durable_state(&fixture.executor, &faults, &target).await?;
    } else {
        let hook = Arc::new(GateBeforeStage::new(target.clone(), stage));
        fixture.executor.set_worker_deletion_hook(hook.clone());
        deleting = Some((
            hook.clone(),
            tokio::spawn({
                let executor = fixture.executor.clone();
                let target_worker = fixture.target_worker.clone();
                async move { executor.delete_worker(&target_worker).await }
            }),
        ));
        hook.wait_until_gated().await?;
    }
    assert!(
        fixture.executor.worker_is_cached(&target).await,
        "the deleting generation must still be cached while the deletion is held"
    );

    let mut calls = Vec::new();
    for method in KEPT_RPC_CALLS {
        let answer = tokio::time::timeout(
            ANSWER_TIMEOUT,
            fixture.executor.invoke_and_await_agent(
                &fixture.caller_component,
                &fixture.caller,
                method,
                data_value!("increment"),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("{method} did not finish while the deletion was held"))??
        .into_typed::<Result<(), String>>()?;
        calls.push((method.to_string(), answer));
    }

    if let Some((hook, deleting)) = deleting {
        hook.release();
        tokio::time::timeout(RACE_STEP_TIMEOUT, deleting)
            .await
            .map_err(|_| anyhow::anyhow!("the deletion did not finish"))???;
    }
    Ok(GatedDeletionAnswers {
        calls,
        panics: race_panics_naming(&target_name),
    })
}

fn kept_answers_without_a_panic(
    answers: GatedDeletionAnswers,
) -> Vec<(String, Result<(), String>)> {
    assert!(
        answers.panics.is_empty(),
        "the kept calls must not panic on the stopped state actor, which aborts an executor built \
         with panic = \"abort\": {:#?}",
        answers.panics
    );
    answers.calls
}

fn assert_refused_as_being_deleted(calls: Vec<(String, Result<(), String>)>) {
    for (method, answer) in calls {
        assert!(
            matches!(
                &answer,
                Err(error) if error.starts_with("RpcError::RemoteAgentError(")
                    && error.contains("being deleted")
            ),
            "{method} through a client to a target being deleted must get the deletion refusal: \
             {answer:?}"
        );
    }
}

#[test]
#[timeout("2m")]
async fn kept_handle_to_a_child_whose_durable_state_is_removed_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let answers = kept_calls_during_gated_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        WorkerDeletionStage::CacheRemoved,
        false,
        "removed",
    )
    .await?;
    for (method, answer) in kept_answers_without_a_panic(answers) {
        assert!(
            matches!(&answer, Err(error) if error.starts_with("RpcError::NotFound(")),
            "{method} through a client to a target whose durable state is removed must fail as \
             not found: {answer:?}"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
async fn kept_handle_to_a_child_being_deleted_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let answers = kept_calls_during_gated_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        WorkerDeletionStage::DurableStateRemoved,
        false,
        "running",
    )
    .await?;
    assert_refused_as_being_deleted(kept_answers_without_a_panic(answers));
    Ok(())
}

#[test]
#[timeout("2m")]
async fn kept_handle_to_a_child_whose_deletion_failed_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let answers = kept_calls_during_gated_deletion(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        WorkerDeletionStage::DurableStateRemoved,
        true,
        "failed",
    )
    .await?;
    assert_refused_as_being_deleted(kept_answers_without_a_panic(answers));
    Ok(())
}

/// The session starts that main's deletion tests send: await, an immediate schedule and a
/// schedule an hour ahead.
const DELETION_SESSION_CALLS: [SessionCall; 3] = [
    SessionCall::Await,
    SessionCall::Trigger,
    SessionCall::ScheduleLater,
];

/// Sends `call` to `target` with `fingerprint` and describes how the executor answered it.
async fn session_answer(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    target: &AgentId,
    call: SessionCall,
    fingerprint: AgentFingerprint,
) -> String {
    let answer = tokio::time::timeout(
        ANSWER_TIMEOUT,
        session_call(
            executor,
            component,
            target,
            call,
            "increment",
            fingerprint,
            IdempotencyKey::fresh(),
        ),
    )
    .await;
    match answer {
        Err(_) => format!("{call:?}: timed out"),
        Ok(Ok(())) => format!("{call:?}: admitted"),
        Ok(Err(error)) => format!("{call:?}: {error:#}"),
    }
}

// A session start that names an incarnation by its fingerprint gets the deletion refusal while a
// deletion of that incarnation runs, because the deletion can still fail and leave the agent in
// place, and not found once the deletion has removed its durable state.
#[test]
#[timeout("5m")]
async fn expected_fingerprint_of_a_deleting_incarnation_is_not_found_once_removed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    watch_race_panics();
    let mut failures = Vec::new();
    for (stage, expected) in [
        (
            WorkerDeletionStage::ExecutionFenced,
            InvocationRejectionReason::Validation,
        ),
        (
            WorkerDeletionStage::StreamsCleaned,
            InvocationRejectionReason::Validation,
        ),
        (
            WorkerDeletionStage::DurableStateRemoved,
            InvocationRejectionReason::Validation,
        ),
        (
            WorkerDeletionStage::CacheRemoved,
            InvocationRejectionReason::NotFound,
        ),
    ] {
        let name = format!("{RACE_TARGET_PREFIX}session-{stage:?}");
        let callee = SessionCallee::new(last_unique_id, deps, agent_counters, &name).await?;
        let fingerprint = callee.fingerprint().await?;
        let target =
            OwnedAgentId::new(callee.context.default_environment_id, &callee.target_worker);
        let hook = Arc::new(GateBeforeStage::new(target, stage));
        callee.executor.set_worker_deletion_hook(hook.clone());
        let deleting = tokio::spawn({
            let executor = callee.executor.clone();
            let target_worker = callee.target_worker.clone();
            async move { executor.delete_worker(&target_worker).await }
        });
        hook.wait_until_gated().await?;
        for call in DELETION_SESSION_CALLS {
            // Before the deletion fences execution, a delayed schedule is accepted into the
            // scheduler, which drops it when it fires because its incarnation is gone.
            if stage == WorkerDeletionStage::ExecutionFenced
                && matches!(call, SessionCall::ScheduleLater)
            {
                continue;
            }
            let answer = session_answer(
                &callee.executor,
                &callee.component,
                &callee.target_worker,
                call,
                fingerprint,
            )
            .await;
            if !answer.contains(&format!(
                "Agent invocation rejected ({}):",
                expected.as_str_name()
            )) {
                failures.push(format!("{stage:?} {answer}"));
            }
        }
        hook.release();
        let _ = tokio::time::timeout(RACE_STEP_TIMEOUT, deleting).await;
        failures.extend(race_panics_naming(&name));
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

// A deletion that fails after it stopped the state actor leaves the agent in place, with the
// stopped generation still cached. A session start that names that incarnation gets the deletion
// refusal, and the executor keeps serving: the retried deletion succeeds.
#[test]
#[timeout("4m")]
async fn expected_fingerprint_after_a_failed_deletion_gets_the_deletion_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    watch_race_panics();
    let name = format!("{RACE_TARGET_PREFIX}session-failed-delete");
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor =
        start_with_overrides(deps, &context, fault_injecting_key_value_storage(&faults)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let worker = executor
        .start_agent(&component.id, agent_id!("Counter", &name))
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker).await?.fingerprint;
    let target = OwnedAgentId::new(context.default_environment_id, &worker);

    fail_deletion_at_durable_state(&executor, &faults, &target).await?;
    assert!(
        executor.get_worker_metadata_opt(&worker).await?.is_some(),
        "the failed deletion leaves the agent in place"
    );

    let mut failures = Vec::new();
    for call in DELETION_SESSION_CALLS
        .into_iter()
        .chain([SessionCall::Lookup])
    {
        let answer = session_answer(&executor, &component, &worker, call, fingerprint).await;
        if !(answer.contains(&format!(
            "Agent invocation rejected ({}):",
            InvocationRejectionReason::Validation.as_str_name()
        )) && answer.contains("being deleted"))
        {
            failures.push(answer);
        }
    }
    failures.extend(race_panics_naming(&name));
    assert!(failures.is_empty(), "{failures:#?}");

    executor.delete_worker(&worker).await?;
    assert!(
        executor.get_worker_metadata_opt(&worker).await?.is_none(),
        "the retried deletion removes the agent"
    );
    Ok(())
}

/// How the deletion of the target goes while a redelivered kept call reads the target's result.
#[derive(Clone, Copy, Debug)]
enum DeletionDuringRead {
    /// The deletion stopped the oplog and is held at the removal of the durable state.
    Running,
    /// The deletion removed the durable state.
    Removed,
    /// The removal of the durable state failed after the deletion stopped the oplog.
    Failed,
    /// The deletion removed the durable state, and a new incarnation of the target was created.
    Recreated,
}

/// How a kept client sends a call again.
#[derive(Clone, Copy, Debug)]
enum KeptDelivery {
    /// It waits for the result.
    Await,
    /// It only triggers the call.
    Trigger,
}

/// Which read of a lazily kept result a redelivered kept call is held at.
#[derive(Clone, Copy, Debug)]
enum ResultRead {
    /// The read of the result's oplog entry.
    Entry,
    /// The download of the result's payload, which the executor keeps outside the oplog entry.
    Payload,
    /// The lookup in the result index, for a result that the agent status no longer holds. The
    /// lookup fails after the deletion stopped the oplog, so the call falls back to the oplog
    /// scan, which the stopped oplog refuses.
    IndexFallback,
    /// The fallback after a failed lookup in the result index. The deletion is held after it
    /// closed the status barriers, the lookup fails, and the deletion stops the oplog and removes
    /// the durable state while the fallback is held at its first read, of the result index or of
    /// the oplog.
    FallbackRead,
}

/// Calls `increment` on `target` the way a kept client does: through the executor's RPC service,
/// with `key` and the fingerprint of the incarnation the client activated.
async fn kept_increment(
    rpc: &Arc<dyn Rpc>,
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    target: &AgentId,
    caller: &AgentId,
    fingerprint: AgentFingerprint,
    key: &IdempotencyKey,
) -> Result<(), RpcError> {
    let (_, input) = data_value!().into_parts();
    rpc.invoke_and_await(
        &OwnedAgentId::new(component.environment_id, target),
        Some(key.clone()),
        golem_common::model::agent::InvocationFreshnessDisposition::MayExist,
        Some(fingerprint),
        "increment".to_string(),
        input,
        component.account_id,
        caller,
        &[],
        InvocationContextStack::fresh(),
        Vec::new(),
        &executor.auth_ctx(),
        None,
    )
    .await
    .map(|_| ())
}

/// Triggers `increment` on `target` the way a kept client does, as [`kept_increment`] calls it.
async fn kept_increment_trigger(
    rpc: &Arc<dyn Rpc>,
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    target: &AgentId,
    caller: &AgentId,
    fingerprint: AgentFingerprint,
    key: &IdempotencyKey,
) -> Result<(), RpcError> {
    let (_, input) = data_value!().into_parts();
    rpc.invoke(
        &OwnedAgentId::new(component.environment_id, target),
        Some(key.clone()),
        golem_common::model::agent::InvocationFreshnessDisposition::MayExist,
        Some(fingerprint),
        "increment".to_string(),
        input,
        component.account_id,
        caller,
        &[],
        InvocationContextStack::fresh(),
        Vec::new(),
        &executor.auth_ctx(),
    )
    .await
}

/// Sends a completed kept call again to a target that a new executor loaded, so the target reads
/// the result from its oplog, and holds `read` while `deletion` happens. Returns the answer to the
/// call.
async fn redelivered_kept_call_during_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    name: &str,
    read: ResultRead,
    deletion: DeletionDuringRead,
    delivery: KeptDelivery,
) -> anyhow::Result<Result<(), RpcError>> {
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let rpc_slot: Arc<Mutex<Option<Arc<dyn Rpc>>>> = Arc::default();
    let storage_slot: Arc<Mutex<Option<Arc<dyn KeyValueStorage + Send + Sync>>>> = Arc::default();
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let rpc_slot = rpc_slot.clone();
            move |rpc| {
                *rpc_slot.lock().unwrap() = Some(rpc.clone());
                rpc
            }
        })),
        wrap_key_value_storage: Some(Arc::new({
            let faults = faults.clone();
            let storage_slot = storage_slot.clone();
            move |storage| {
                *storage_slot.lock().unwrap() = Some(storage.clone());
                Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            }
        })),
        configure: match read {
            ResultRead::Entry => None,
            // Every payload, the result included, is kept outside its oplog entry.
            ResultRead::Payload => Some(Arc::new(|config: &mut GolemConfig| {
                config.oplog.max_payload_size = 0
            })),
            // The agent status keeps only a one-bit Bloom filter and no result, so the call looks
            // its result up in the index.
            ResultRead::IndexFallback => Some(Arc::new(|config: &mut GolemConfig| {
                config.invocation_results.recent_capacity = 0;
                config.invocation_results.bloom_bits = 1;
                config.invocation_results.bloom_hashes = 1;
            })),
            // Without the background status flush, only the call reads the result index while
            // it is held.
            ResultRead::FallbackRead => Some(Arc::new(|config: &mut GolemConfig| {
                config.invocation_results.recent_capacity = 0;
                config.invocation_results.bloom_bits = 1;
                config.invocation_results.bloom_hashes = 1;
                config.agent_status_flush.enabled = false;
            })),
        },
        ..TestExecutorOverrides::default()
    };
    let rpc = || {
        rpc_slot
            .lock()
            .unwrap()
            .clone()
            .expect("the executor's RPC service is captured")
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let target = agent_id!("Counter", name);
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let caller_worker = executor
        .start_agent(
            &component.id,
            agent_id!("Counter", &format!("{name}-caller")),
        )
        .await?;
    let fingerprint = executor
        .get_worker_metadata(&target_worker)
        .await?
        .fingerprint;
    let key = IdempotencyKey::fresh();
    kept_increment(
        &rpc(),
        &executor,
        &component,
        &target_worker,
        &caller_worker,
        fingerprint,
        &key,
    )
    .await
    .map_err(|error| anyhow::anyhow!("the first kept call failed: {error:?}"))?;
    let result_index = executor
        .get_oplog(&target_worker, OplogIndex::INITIAL)
        .await?
        .iter()
        .rev()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .map(|entry| entry.oplog_index)
        .ok_or_else(|| anyhow::anyhow!("the first kept call has no result in the oplog"))?;
    let result_payload = executor
        .stored_oplog(&target_worker)
        .await
        .into_iter()
        .rev()
        .find_map(|entry| match entry {
            OplogEntry::AgentInvocationFinished {
                result: OplogPayload::External { payload_id, .. },
                ..
            } => Some(payload_id),
            _ => None,
        });

    // A new executor loads the target with no result in memory.
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor
        .invoke_and_await_agent(&component, &target, "count", data_value!())
        .await?;
    let mut fallback_hold = None;
    let (read_entered, release_read) = match read {
        ResultRead::Entry => executor.gate_next_oplog_read(&target_worker, result_index),
        ResultRead::Payload => {
            let payload_id = result_payload
                .ok_or_else(|| anyhow::anyhow!("the result payload is not external"))?;
            executor.gate_next_oplog_payload_read(&target_worker, payload_id)
        }
        // The index lookup is held, then fails, so the call reaches the fallback.
        ResultRead::IndexFallback => {
            let lookup = faults.gate_next(
                "lookup_invocation_result_index",
                KeyValueStorageError::Other("injected: index fails".to_string()),
            );
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                lookup.entered().await;
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                lookup.release();
            });
            (entered_rx, release_tx)
        }
        // The index lookup is held until the deletion is held. The lookup then fails, and the
        // fallback is held at its first read: the first read of the result index, or the first
        // read of the oplog.
        ResultRead::FallbackRead => {
            let lookup = faults.gate_next(
                "lookup_invocation_result_index",
                KeyValueStorageError::Other("injected: index fails".to_string()),
            );
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
            let (fallback_entered_tx, fallback_entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            fallback_hold = Some((proceed_tx, fallback_entered_rx));
            let faults = faults.clone();
            let executor = executor.clone();
            let target_worker = target_worker.clone();
            tokio::spawn(async move {
                lookup.entered().await;
                let _ = entered_tx.send(());
                let _ = proceed_rx.await;
                let index_read = faults.gate_next_pass("read_invocation_result_index");
                let (oplog_read, release_oplog_read) =
                    executor.gate_next_oplog_read(&target_worker, OplogIndex::INITIAL);
                lookup.release();
                // The gate the fallback does not enter is released at once: the deletion reads
                // the oplog from its first entry too.
                tokio::select! {
                    _ = index_read.entered() => {
                        let _ = release_oplog_read.send(());
                        let _ = fallback_entered_tx.send(());
                        let _ = release_rx.await;
                        index_read.release();
                    }
                    _ = oplog_read => {
                        index_read.release();
                        let _ = fallback_entered_tx.send(());
                        let _ = release_rx.await;
                        let _ = release_oplog_read.send(());
                    }
                }
            });
            (entered_rx, release_tx)
        }
    };
    let redelivery = tokio::spawn({
        let rpc = rpc();
        let executor = executor.clone();
        let component = component.clone();
        let target_worker = target_worker.clone();
        let key = key.clone();
        async move {
            match delivery {
                KeptDelivery::Await => {
                    kept_increment(
                        &rpc,
                        &executor,
                        &component,
                        &target_worker,
                        &caller_worker,
                        fingerprint,
                        &key,
                    )
                    .await
                }
                KeptDelivery::Trigger => {
                    kept_increment_trigger(
                        &rpc,
                        &executor,
                        &component,
                        &target_worker,
                        &caller_worker,
                        fingerprint,
                        &key,
                    )
                    .await
                }
            }
        }
    });
    tokio::time::timeout(RACE_STEP_TIMEOUT, read_entered)
        .await
        .map_err(|_| anyhow::anyhow!("the redelivered call did not read its result"))??;

    let owned_target = OwnedAgentId::new(context.default_environment_id, &target_worker);
    let mut held_deletion = None;
    match deletion {
        DeletionDuringRead::Running => {
            let hook = Arc::new(GateBeforeStage::new(
                owned_target,
                WorkerDeletionStage::DurableStateRemoved,
            ));
            executor.set_worker_deletion_hook(hook.clone());
            let deleting = tokio::spawn({
                let executor = executor.clone();
                let target_worker = target_worker.clone();
                async move { executor.delete_worker(&target_worker).await }
            });
            hook.wait_until_gated().await?;
            let removal = faults.pause_next("remove");
            hook.release();
            tokio::time::timeout(RACE_STEP_TIMEOUT, removal.entered())
                .await
                .map_err(|_| anyhow::anyhow!("the deletion did not reach the removal"))?;
            held_deletion = Some((deleting, removal));
        }
        DeletionDuringRead::Removed => {
            if let Some((proceed, fallback_entered)) = fallback_hold.take() {
                // The status barriers are closed, and the oplog is not retired yet.
                let hook = Arc::new(GateBeforeStage::new(
                    owned_target.clone(),
                    WorkerDeletionStage::RuntimeStopped,
                ));
                executor.set_worker_deletion_hook(hook.clone());
                let deleting = tokio::spawn({
                    let executor = executor.clone();
                    let target_worker = target_worker.clone();
                    async move { executor.delete_worker(&target_worker).await }
                });
                hook.wait_until_gated().await?;
                let _ = proceed.send(());
                tokio::time::timeout(RACE_STEP_TIMEOUT, fallback_entered)
                    .await
                    .map_err(|_| anyhow::anyhow!("the fallback did not read"))??;
                hook.release();
                tokio::time::timeout(RACE_STEP_TIMEOUT, deleting)
                    .await
                    .map_err(|_| anyhow::anyhow!("the deletion did not finish"))???;
            } else {
                tokio::time::timeout(RACE_STEP_TIMEOUT, executor.delete_worker(&target_worker))
                    .await
                    .map_err(|_| anyhow::anyhow!("the deletion did not finish"))??;
            }
        }
        DeletionDuringRead::Failed => {
            fail_deletion_at_durable_state(&executor, &faults, &owned_target).await?;
        }
        DeletionDuringRead::Recreated => {
            tokio::time::timeout(RACE_STEP_TIMEOUT, executor.delete_worker(&target_worker))
                .await
                .map_err(|_| anyhow::anyhow!("the deletion did not finish"))??;
            executor
                .invoke_and_await_agent(&component, &target, "count", data_value!())
                .await?;
        }
    }

    let _ = release_read.send(());
    let answer = tokio::time::timeout(RACE_STEP_TIMEOUT, redelivery).await;
    if let Some((deleting, removal)) = held_deletion {
        removal.release();
        let _ = tokio::time::timeout(RACE_STEP_TIMEOUT, deleting).await;
    }
    let answer = answer
        .map_err(|_| anyhow::anyhow!("the redelivered call did not answer"))?
        .map_err(|error| anyhow::anyhow!("the redelivered call did not finish: {error}"))?;
    if matches!(
        deletion,
        DeletionDuringRead::Removed | DeletionDuringRead::Recreated
    ) {
        let storage = storage_slot
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("the executor has no key-value storage"))?;
        let index = storage
            .keys(
                "test",
                "invocation_result_index_of_the_deleted_incarnation",
                KeyValueStorageNamespace::AgentInvocationResultIndex {
                    agent_id: target_worker.clone(),
                    fingerprint,
                },
            )
            .await?;
        anyhow::ensure!(
            index.is_empty(),
            "the deleted incarnation has an invocation-result index again: {index:?}"
        );
    }
    if matches!(deletion, DeletionDuringRead::Recreated) {
        let count = executor
            .invoke_and_await_agent(&component, &target, "count", data_value!())
            .await?
            .into_typed::<u32>()?;
        anyhow::ensure!(
            count == 0,
            "the call of the deleted incarnation ran on the new incarnation"
        );
    }
    Ok(answer)
}

// A kept client sends a completed call again, as a caller does that lost the response. The target,
// loaded again, reads the result from its oplog: the entry, the payload when the result is kept
// outside the entry, and the fallback after a failed lookup in the result index. A deletion that
// stops the oplog while that read waits answers the call as it answers a pinned status read: the
// deletion refusal while the deletion runs, not found once the durable state is removed, also when
// a new incarnation exists, and an error after a failed deletion. The call does not write the
// invocation-result index that the deletion removed, and it never runs on a new incarnation.
// No answer panics on the stopped oplog, which aborts an executor built with panic = "abort".
#[test]
#[timeout("5m")]
async fn redelivered_kept_call_reading_its_result_during_a_deletion_does_not_panic(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    watch_race_panics();
    let mut failures = Vec::new();
    for (read, deletion, delivery) in [
        (
            ResultRead::Entry,
            DeletionDuringRead::Running,
            KeptDelivery::Await,
        ),
        (
            ResultRead::Entry,
            DeletionDuringRead::Removed,
            KeptDelivery::Await,
        ),
        (
            ResultRead::Entry,
            DeletionDuringRead::Failed,
            KeptDelivery::Await,
        ),
        (
            ResultRead::Payload,
            DeletionDuringRead::Removed,
            KeptDelivery::Await,
        ),
        (
            ResultRead::IndexFallback,
            DeletionDuringRead::Running,
            KeptDelivery::Trigger,
        ),
        (
            ResultRead::IndexFallback,
            DeletionDuringRead::Removed,
            KeptDelivery::Trigger,
        ),
        (
            ResultRead::IndexFallback,
            DeletionDuringRead::Failed,
            KeptDelivery::Trigger,
        ),
        (
            ResultRead::IndexFallback,
            DeletionDuringRead::Recreated,
            KeptDelivery::Trigger,
        ),
        (
            ResultRead::FallbackRead,
            DeletionDuringRead::Removed,
            KeptDelivery::Trigger,
        ),
    ] {
        let name = format!("{RACE_TARGET_PREFIX}read-{read:?}-{deletion:?}-{delivery:?}");
        let answer = redelivered_kept_call_during_deletion(
            last_unique_id,
            deps,
            agent_counters,
            &name,
            read,
            deletion,
            delivery,
        )
        .await?;
        let refused_as_being_deleted = matches!(
            &answer,
            Err(RpcError::RemoteAgentError { error })
                if matches!(error.as_ref(), AgentError::InvalidInput(details)
                    if details == "Worker is being deleted")
        );
        let expected = match deletion {
            DeletionDuringRead::Running => refused_as_being_deleted,
            DeletionDuringRead::Removed | DeletionDuringRead::Recreated => {
                matches!(answer, Err(RpcError::NotFound { .. }))
            }
            DeletionDuringRead::Failed => {
                matches!(answer, Err(RpcError::RemoteInternalError { .. }))
            }
        };
        if !expected {
            failures.push(format!("{read:?} {deletion:?} {delivery:?}: {answer:?}"));
        }
        failures.extend(race_panics_naming(&name));
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

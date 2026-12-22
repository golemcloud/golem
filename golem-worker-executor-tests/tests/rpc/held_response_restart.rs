use super::*;
use golem_common::model::AgentFingerprint;
use golem_common::model::agent::{AgentConfigEntryDto, InvocationFreshnessDisposition};
use golem_common::model::card::ScopeCard;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_worker_executor::services::rpc::{Rpc, RpcDemand};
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
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);

/// How long a test waits for the target to apply the effect of the held dispatch, and for the
/// caller to finish after the restart.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// The position of the future's dispatch among the dispatches of `increment`: the first one is
/// the call that activated the kept client.
const KEPT_FUTURE_DISPATCH: usize = 1;

/// Records the idempotency key of every dispatch of `method`. The dispatch at position `held`
/// reaches the target, which runs its effect and returns, but the caller never receives the
/// response: the call stays pending until the executor is dropped.
struct HoldResponseRpc {
    inner: Arc<dyn Rpc>,
    method: &'static str,
    held: usize,
    attempts: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
    effect_applied: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Rpc for HoldResponseRpc {
    async fn create_demand(
        &self,
        agent: &OwnedAgentId,
        method: &str,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        self.inner
            .create_demand(
                agent, method, created_by, caller, env, stack, config, auth, key, freshness,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        agent: &OwnedAgentId,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method: String,
        input: SchemaValue,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
    ) -> Result<SchemaValue, RpcError> {
        let hold = method == self.method && {
            let mut attempts = self.attempts.lock().unwrap();
            attempts.push(key.clone());
            attempts.len() == self.held + 1
        };
        let result = self
            .inner
            .invoke_and_await(
                agent,
                key,
                freshness,
                expected_callee_fingerprint,
                method,
                input,
                created_by,
                caller,
                env,
                stack,
                config,
                auth,
                card,
            )
            .await;
        if hold {
            self.effect_applied.notify_one();
            std::future::pending::<()>().await;
        }
        result
    }

    async fn invoke(
        &self,
        agent: &OwnedAgentId,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method: String,
        input: SchemaValue,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
    ) -> Result<(), RpcError> {
        self.inner
            .invoke(
                agent,
                key,
                freshness,
                expected_callee_fingerprint,
                method,
                input,
                created_by,
                caller,
                env,
                stack,
                config,
                auth,
            )
            .await
    }
}

/// `grow_memory_before_rpc_activation` grows memory between creating the durable RPC target and
/// calling it. The target activation is a durable `WriteRemote` call, so its committed `End`, not
/// the `GrowMemory` hint, is the oplog tip when the invocation `Start` is appended and committed.
#[test]
#[timeout("3m")]
async fn durable_rpc_after_activation_redispatches_with_the_same_key_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    held_response_restart_case(
        last_unique_id,
        deps,
        fixture,
        agent_id!("CancelTester", "held-response-caller"),
        "grow_memory_before_rpc_activation",
        data_value!("held-response-target"),
        0,
        1,
    )
    .await
}

/// Control: the same durable RPC with no hint between target creation and the call.
#[test]
#[timeout("3m")]
async fn durable_rpc_without_hint_redispatches_with_the_same_key_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    held_response_restart_case(
        last_unique_id,
        deps,
        fixture,
        agent_id!("RpcAuthTester", "held-response-caller"),
        "try_call_counter",
        data_value!("held-response-target"),
        0,
        1,
    )
    .await
}

/// `durable_operation_after_rpc_result("async-rpc")` calls `inc_by(1)`, grows memory, then calls
/// `inc_by(7)` on the same activated target. The uncommitted `GrowMemory` hint is the oplog tip when
/// the second RPC begins; its Start barrier must preserve both the hint and the call before dispatch.
#[test]
#[timeout("3m")]
async fn durable_rpc_after_uncommitted_hint_redispatches_with_the_same_key_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    held_response_restart_case(
        last_unique_id,
        deps,
        fixture,
        agent_id!("CancelTester", "held-response-caller"),
        "durable_operation_after_rpc_result",
        data_value!("held-response-target", "async-rpc"),
        1,
        8,
    )
    .await
}

async fn held_response_restart_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    caller_id: ParsedAgentId,
    method: &str,
    input: TypedSchemaValue,
    held: usize,
    expected_count: u64,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let effect_applied = Arc::new(tokio::sync::Notify::new());
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let attempts = attempts.clone();
            let effect_applied = effect_applied.clone();
            move |rpc| {
                Arc::new(HoldResponseRpc {
                    inner: rpc,
                    method: "inc_by",
                    held,
                    attempts: attempts.clone(),
                    effect_applied: effect_applied.clone(),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let target_id = agent_id!("RpcCounter", "held-response-target");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_id = caller_id.clone();
        let key = key.clone();
        let method = method.to_string();
        let input = input.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(&component, &caller_id, &key, &method, input)
                .await
        })
    };
    tokio::time::timeout(RESPONSE_TIMEOUT, effect_applied.notified()).await?;
    let stored_before_crash = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(
        executor
            .stored_oplog(&caller)
            .await
            .iter()
            .filter(|entry| matches!(entry,
                golem_common::model::oplog::OplogEntry::Start { function_name, .. }
                    if function_name.to_string() == "golem::rpc::wasm-rpc::invoke_and_await"))
            .count(),
        held + 1,
        "every dispatched RPC must already have a committed Start before its response arrives"
    );
    invocation.abort();
    let _ = invocation.await;
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides).await?;
    tokio::time::timeout(
        RESPONSE_TIMEOUT,
        executor.invoke_and_await_agent_with_key(&component, &caller_id, &key, method, input),
    )
    .await??;

    let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let attempts = attempts.lock().unwrap().clone();
    let count = executor
        .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    let rpc_starts = |oplog: &[PublicOplogEntryWithIndex]| {
        oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
            })
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    let context = format!(
        "caller {caller_id}.{method}; target count: {count}; dispatch keys: {attempts:?}; \
         RPC Starts stored before the crash: {:?}; RPC Starts after recovery: {:?}",
        rpc_starts(&stored_before_crash),
        rpc_starts(&recovered),
    );

    assert_eq!(attempts.len(), held + 2, "{context}");
    assert!(attempts[held].is_some(), "{context}");
    assert_eq!(
        attempts[held + 1],
        attempts[held],
        "the redispatch must reuse the key of the dispatch whose response was lost; {context}"
    );
    assert_eq!(
        count, expected_count,
        "the target must apply each effect once; {context}"
    );
    Ok(())
}

/// A scalar RPC future on a kept client whose response was lost is dispatched again when the
/// caller is rebuilt, naming the incarnation that the client activated. When a deletion removed
/// that incarnation meanwhile, the guest gets `NotFound`, and the dispatch neither recreates the
/// target nor invokes it. The rebuilt client has not activated the target yet, so the redispatch
/// takes the fingerprint from the deferred activation of the recorded one.
#[test]
#[timeout("3m")]
async fn kept_rpc_future_redispatched_to_a_deleted_target_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let effect_applied = Arc::new(tokio::sync::Notify::new());
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let attempts = attempts.clone();
            let effect_applied = effect_applied.clone();
            move |rpc| {
                Arc::new(HoldResponseRpc {
                    inner: rpc,
                    method: "increment",
                    held: KEPT_FUTURE_DISPATCH,
                    attempts: attempts.clone(),
                    effect_applied: effect_applied.clone(),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let caller_id = agent_id!("GolemHostApi", "held-future-caller");
    executor
        .start_agent(&caller_component.id, caller_id.clone())
        .await?;
    let kept = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller_id,
            "keep_agent_rpc",
            data_value!("Counter", "held-future-target", "increment"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(kept, Ok(()));
    let target_worker = AgentId::from_agent_id(
        target_component.id,
        &agent_id!("Counter", "held-future-target"),
    )
    .map_err(anyhow::Error::msg)?;
    let key = IdempotencyKey::fresh();
    let method = "kept_agent_rpc_async_invoke_and_await_result";

    let invocation = {
        let executor = executor.clone();
        let caller_component = caller_component.clone();
        let caller_id = caller_id.clone();
        let key = key.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(
                    &caller_component,
                    &caller_id,
                    &key,
                    method,
                    data_value!("increment"),
                )
                .await
        })
    };
    tokio::time::timeout(RESPONSE_TIMEOUT, effect_applied.notified()).await?;
    executor.delete_worker(&target_worker).await?;
    invocation.abort();
    let _ = invocation.await;
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides).await?;
    let result = tokio::time::timeout(
        RESPONSE_TIMEOUT,
        executor.invoke_and_await_agent_with_key(
            &caller_component,
            &caller_id,
            &key,
            method,
            data_value!("increment"),
        ),
    )
    .await??
    .into_typed::<Result<(), String>>()?;
    let attempts = attempts.lock().unwrap().clone();

    assert!(
        matches!(&result, Err(error) if error.starts_with("RpcError::NotFound(")),
        "the future of a client of a deleted incarnation must fail as not found: {result:?}"
    );
    assert_eq!(
        attempts.len(),
        KEPT_FUTURE_DISPATCH + 2,
        "the rebuilt caller must dispatch the lost call once more: {attempts:?}"
    );
    assert_eq!(
        attempts[KEPT_FUTURE_DISPATCH + 1],
        attempts[KEPT_FUTURE_DISPATCH],
        "the second dispatch must reuse the key of the dispatch whose response was lost"
    );
    assert!(
        executor
            .get_worker_metadata_opt(&target_worker)
            .await?
            .is_none(),
        "the second dispatch must not recreate the deleted target"
    );
    Ok(())
}

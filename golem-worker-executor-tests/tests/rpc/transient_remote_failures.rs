// Transient failures of the remote steps of a guest `trigger` and of a guest handle `await`,
// injected through the `HandleProbe` agent of the Rust RPC fixture: a trigger whose target
// accepted the invocation but whose answer kept failing, and a handle await whose target was
// briefly unreachable.

use super::guest_invocation_handles::{HANDLE_AWAIT, HandleAnswer, ends_of, started, starts_of};
use super::*;
use golem_common::model::agent::{AgentConfigEntryDto, InvocationFreshnessDisposition};
use golem_common::model::card::ScopeCard;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_worker_executor::services::rpc::{Rpc, RpcDemand};
use golem_worker_executor::worker::target::ResolvedTarget;
use pretty_assertions::assert_eq;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);

/// Fails remote steps on purpose. Each of the first `invoke_failures` `inc_by` triggers reaches
/// the target, which accepts the invocation, and then answers the caller with a transient error.
/// Each of the first `handle_failures` handle operations fails with an operational error without
/// reaching the target. Records the idempotency key of every `inc_by` trigger.
struct TransientFailures {
    inner: Arc<dyn Rpc>,
    invoke_failures: Arc<AtomicUsize>,
    handle_failures: Arc<AtomicUsize>,
    invoke_keys: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
}

fn take_one(failures: &AtomicUsize) -> bool {
    failures
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        })
        .is_ok()
}

#[async_trait]
impl Rpc for TransientFailures {
    async fn wake_waiter(
        &self,
        waiter: &golem_worker_executor::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        self.inner.wake_waiter(waiter).await
    }

    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        self.inner.relay_awaited_rpc(request).await
    }

    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &golem_common::model::caller::Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        if take_one(&self.handle_failures) {
            return Err(WorkerExecutorError::ShardingNotReady);
        }
        self.inner
            .invocation_handle(
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contracts,
            )
            .await
    }

    async fn create_and_initialize(
        &self,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        self.inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await
    }

    async fn schedule_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: golem_common::model::AgentFingerprint,
        request_key: golem_common::model::InvocationRequestKey,
        invocation: golem_common::model::AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &golem_common::model::AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        self.inner
            .schedule_invocation(
                owned_agent_id,
                expected_fingerprint,
                request_key,
                invocation,
                scheduled_at,
                self_agent_id,
                auth_ctx,
            )
            .await
    }

    async fn create_demand(
        &self,
        agent: ResolvedTarget,
        method: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        callee_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        self.inner
            .create_demand(
                agent,
                method,
                invocation,
                created_by,
                caller,
                env,
                stack,
                callee_caller,
                ancestors,
                parent_invocation,
                config,
                auth,
                key,
                freshness,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        agent: ResolvedTarget,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method: String,
        input: SchemaValue,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        callee_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError> {
        self.inner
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
                callee_caller,
                ancestors,
                parent_invocation,
                config,
                auth,
                card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn invoke(
        &self,
        agent: ResolvedTarget,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method: String,
        input: SchemaValue,
        created_by: AccountId,
        caller: &AgentId,
        env: &[(String, String)],
        stack: InvocationContextStack,
        callee_caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
    ) -> Result<(), RpcError> {
        let increment = method == "inc_by";
        if increment {
            self.invoke_keys.lock().unwrap().push(key.clone());
        }
        let result = self
            .inner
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
                callee_caller,
                ancestors,
                parent_invocation,
                config,
                auth,
            )
            .await;
        if increment && result.is_ok() && take_one(&self.invoke_failures) {
            return Err(RpcError::RemoteInternalError {
                details: "the answer of the target was lost".to_string(),
            });
        }
        result
    }
}

const TRIGGER: &str = "golem::rpc::wasm-rpc::trigger";

/// A retry policy that applies only to operations with the given verb. Its priority is above the
/// default policies of the executor configuration.
fn quick_retries_for(verb: &str, max_retries: u32) -> NamedRetryPolicy {
    NamedRetryPolicy {
        name: format!("quick-retries-for-{verb}"),
        priority: 100,
        predicate: Predicate::PropEq {
            property: "verb".to_string(),
            value: PredicateValue::Text(verb.to_string()),
        },
        policy: RetryPolicy::CountBox {
            max_retries,
            inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(10))),
        },
    }
}

struct Injected {
    overrides: TestExecutorOverrides,
    invoke_keys: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
}

fn inject(
    invoke_failures: usize,
    handle_failures: usize,
    retry_policies: Vec<NamedRetryPolicy>,
) -> Injected {
    let invoke_failures = Arc::new(AtomicUsize::new(invoke_failures));
    let handle_failures = Arc::new(AtomicUsize::new(handle_failures));
    let invoke_keys = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        retry_policies: Some(retry_policies),
        wrap_rpc: Some(Arc::new({
            let invoke_keys = invoke_keys.clone();
            move |inner| {
                Arc::new(TransientFailures {
                    inner,
                    invoke_failures: invoke_failures.clone(),
                    handle_failures: handle_failures.clone(),
                    invoke_keys: invoke_keys.clone(),
                })
            }
        })),
        ..Default::default()
    };
    Injected {
        overrides,
        invoke_keys,
    }
}

/// The `retrying_start_index` of every `Error` entry: `Some` for a retry in the call, `None` for
/// a trap.
fn error_retrying_starts(oplog: &[PublicOplogEntryWithIndex]) -> Vec<Option<OplogIndex>> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Error(params) => Some(params.retrying_start_index),
            _ => None,
        })
        .collect()
}

/// The target accepted the triggered invocation, but its answer failed more often than the
/// trigger's retries in the call allow. The trigger must not tell the guest that the invocation
/// was not accepted: the call traps, and its repair sends the invocation again with the same key,
/// so the guest gets the handle and the target runs the invocation once.
#[test]
#[timeout("3m")]
async fn a_trigger_whose_answer_keeps_failing_returns_the_handle_after_repair(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let injected = inject(
        4,
        0,
        vec![
            quick_retries_for("trigger", 3),
            quick_retries_for("trap", 10),
        ],
    );
    let executor = start_with_overrides(deps, &context, injected.overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let probe = agent_key!("HandleProbe", "lost-trigger-answer-probe");
    let counter = agent_key!("RpcBlockingCounter", "lost-trigger-answer-counter");
    let caller = executor.start_agent(&component.id, probe.clone()).await?;

    let id = executor
        .invoke_and_await_agent(
            &component,
            &probe,
            "trigger_inc_by",
            data_value!("lost-trigger-answer-counter", 5u64),
        )
        .await?
        .into_typed::<String>()?;
    let awaited = executor
        .invoke_and_await_agent(&component, &probe, "await_unit", data_value!(id))
        .await?
        .into_typed::<HandleAnswer>()?;
    let value = executor
        .invoke_and_await_agent(&component, &counter, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;

    let keys = injected.invoke_keys.lock().unwrap().clone();
    assert_eq!(awaited, HandleAnswer::Unit);
    assert_eq!(value, 5, "the target ran the triggered invocation once");
    assert_eq!(
        keys.len(),
        5,
        "four answers failed: three retries in the call, then the repair after the trap"
    );
    assert!(
        keys.iter().all(|key| key.is_some() && key == &keys[0]),
        "every attempt carries the key of the first one: {keys:?}"
    );

    let target = executor.start_agent(&component.id, counter.clone()).await?;
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    assert_eq!(
        started(&target_oplog, "inc_by").len(),
        1,
        "the target started the invocation once"
    );

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let triggers = starts_of(&oplog, TRIGGER);
    let errors = error_retrying_starts(&oplog);
    assert_eq!(
        triggers.len(),
        1,
        "the repair continued the trigger's Start"
    );
    assert_eq!(
        errors,
        vec![
            Some(triggers[0]),
            Some(triggers[0]),
            Some(triggers[0]),
            None
        ],
        "three retries of the trigger in the call, then one trap"
    );
    assert_eq!(
        ends_of(&oplog, triggers[0]),
        1,
        "only the repaired trigger completed: no exhausted error became its result"
    );
    Ok(())
}

/// The target of a handle await was unreachable twice. The call retries in place under the
/// retry policy of the await, so the guest gets the result without a trap of the calling agent.
#[test]
#[timeout("3m")]
async fn a_handle_await_retries_an_unreachable_target_without_a_trap(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let injected = inject(0, 2, vec![quick_retries_for("invocation-await", 3)]);
    let executor = start_with_overrides(deps, &context, injected.overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let probe = agent_key!("HandleProbe", "unreachable-await-probe");
    let caller = executor.start_agent(&component.id, probe.clone()).await?;

    let id = executor
        .invoke_and_await_agent(
            &component,
            &probe,
            "trigger_inc_by",
            data_value!("unreachable-await-counter", 3u64),
        )
        .await?
        .into_typed::<String>()?;
    let awaited = executor
        .invoke_and_await_agent(&component, &probe, "await_unit", data_value!(id))
        .await?
        .into_typed::<HandleAnswer>()?;

    assert_eq!(awaited, HandleAnswer::Unit);
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let awaits = starts_of(&oplog, HANDLE_AWAIT);
    let errors = error_retrying_starts(&oplog);
    assert_eq!(awaits.len(), 1, "one await call, retried in place");
    assert!(
        errors.iter().all(Option::is_some),
        "the await trapped: {errors:?}"
    );
    assert_eq!(
        errors,
        vec![Some(awaits[0]); 2],
        "each unreachable answer is one retry of the await in the call"
    );
    assert_eq!(ends_of(&oplog, awaits[0]), 1, "the await completed once");
    Ok(())
}

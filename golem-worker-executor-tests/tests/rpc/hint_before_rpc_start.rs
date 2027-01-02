use super::*;
use anyhow::Context;
use golem_common::model::agent::{AgentConfigEntryDto, InvocationFreshnessDisposition};
use golem_common::model::card::ScopeCard;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_worker_executor::services::rpc::Rpc;
use golem_worker_executor::worker::target::ResolvedTarget;
use pretty_assertions::assert_eq;
use std::sync::atomic::AtomicBool;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);

/// Records the idempotency key of every `inc_by` dispatch. While armed, the first `inc_by`
/// reaches the target and then never returns, so the caller's `Start` stays without `End`
/// after the target has run.
struct DispatchThenHangRpc {
    hang_after_dispatch: Arc<AtomicBool>,
    dispatched: Arc<tokio::sync::Notify>,
    attempts: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
}

impl DispatchThenHangRpc {
    fn record(&self, method_name: &str, idempotency_key: &Option<IdempotencyKey>) -> bool {
        if method_name != "inc_by" {
            return false;
        }
        self.attempts.lock().unwrap().push(idempotency_key.clone());
        self.hang_after_dispatch.swap(false, Ordering::SeqCst)
    }

    async fn hang(&self) {
        self.dispatched.notify_one();
        std::future::pending::<()>().await
    }
}

#[async_trait]
impl RpcDecorator for DispatchThenHangRpc {
    async fn invoke_and_await(
        &self,
        inner: &dyn Rpc,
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
        let hang = self.record(&method, &key);
        let result = inner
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
            .await;
        if hang {
            self.hang().await;
        }
        result
    }
    async fn invoke(
        &self,
        inner: &dyn Rpc,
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
        let hang = self.record(&method, &key);
        let result = inner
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
        if hang {
            self.hang().await;
        }
        result
    }
}

#[test]
#[timeout("3m")]
async fn awaited_rpc_repair_after_stdout_hint_executes_target_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    repair_after_stdout_hint_executes_target_once(
        last_unique_id,
        deps,
        fixture,
        "await",
        "golem::rpc::wasm-rpc::invoke_and_await",
    )
    .await
}

#[test]
#[timeout("3m")]
async fn triggered_rpc_repair_after_stdout_hint_executes_target_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    repair_after_stdout_hint_executes_target_once(
        last_unique_id,
        deps,
        fixture,
        "trigger",
        "golem::rpc::wasm-rpc::trigger",
    )
    .await
}

/// The caller writes stdout (a hint entry) directly before an RPC `Start`. The executor stops
/// after the target ran `inc_by` but before the caller's `End`; recovery repairs the call.
async fn repair_after_stdout_hint_executes_target_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    mode: &str,
    function_name: &str,
) -> anyhow::Result<()> {
    let hang_after_dispatch = Arc::new(AtomicBool::new(true));
    let dispatched = Arc::new(tokio::sync::Notify::new());
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides {
            wrap_rpc: Some(
                Arc::new(DispatchThenHangRpc {
                    hang_after_dispatch: hang_after_dispatch.clone(),
                    dispatched: dispatched.clone(),
                    attempts: attempts.clone(),
                })
                .wrap_rpc(),
            ),
            ..Default::default()
        },
    )
    .await?;
    let target_name = format!("hint-before-{mode}-target");
    let caller_id = agent_key!("CancelTester", format!("hint-before-{mode}-caller"));
    let target_id = agent_key!("RpcCounter", target_name.clone());
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let target = executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let key = IdempotencyKey::fresh();

    // Live run up to the crash window: the target ran `inc_by`, and the caller has the hint and
    // the `Start` but no `End`.
    // A durable target is dispatched without committing the caller's `Start` first; the gate
    // commits the hint and the `Start` so that recovery finds the call incomplete.
    let mut gate = executor
        .gate_next_rpc_commit(&caller.agent_id, RpcCheckpoint::Start)
        .await;
    let invocation = executor.spawn_invoke_and_await_with_key(
        &component,
        &caller_id,
        &key,
        "inc_after_stdout",
        data_value!(target_name.clone(), mode.to_string()),
    );
    // The first gated `Start` is the activating `get_value`. The caller stays paused in it
    // while the gate is re-armed, so the next gated `Start` is the increment.
    within(
        SETTLE_TIMEOUT,
        "the activating get_value Start",
        gate.committed(),
    )
    .await?;
    let mut increment_gate = executor
        .gate_next_rpc_commit(&caller.agent_id, RpcCheckpoint::Start)
        .await;
    drop(gate);
    within(
        SETTLE_TIMEOUT,
        "the increment Start",
        increment_gate.committed(),
    )
    .await?;
    drop(increment_gate);
    within(SETTLE_TIMEOUT, "the inc_by dispatch", dispatched.notified()).await?;

    let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let start = prefix
        .starts_of(function_name)
        .last()
        .expect("the increment must have a committed Start")
        .oplog_index;
    let hint = start.previous();
    assert!(
        prefix
            .iter()
            .any(|entry| entry.oplog_index == hint
                && matches!(&entry.entry, PublicOplogEntry::Log(_))),
        "the stdout hint must directly precede the increment Start; caller oplog: {}",
        prefix.describe()
    );
    assert!(
        prefix.call(start).ends.is_empty(),
        "the crash window is after the target ran and before the caller's End"
    );
    let live_key = attempts.lock().unwrap()[0].clone();

    // Recovery repairs the call with the same key.
    let executor = executor
        .abort_and_restart(invocation, Teardown::Drop)
        .await?;
    let recovered = within(
        SETTLE_TIMEOUT,
        "the recovered invocation",
        executor.invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            "inc_after_stdout",
            data_value!(target_name, mode.to_string()),
        ),
    )
    .await?;

    // The target ran `inc_by` once, under the key of the original dispatch, and the repaired
    // `Start` has one `End`.
    let count = executor
        .invoke_and_await_typed::<u64>(&component, &target_id, "get_value", data_value!())
        .await?;
    let caller_oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let ends: Vec<_> = caller_oplog
        .call(start)
        .ends
        .iter()
        .map(|entry| entry.oplog_index)
        .collect();
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let increments: Vec<_> = target_oplog
        .method_starts("inc_by")
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method) => {
                    Some((entry.oplog_index, method.invocation_id))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    let attempts = attempts.lock().unwrap().clone();
    let caller_key = executor
        .external_invocation_key(&caller.agent_id, &key, "inc_after_stdout")
        .await?;
    let target_live_key = match &live_key {
        Some(live_key) => Some(
            executor
                .finalized_invocation_key(
                    &target.agent_id,
                    &InvocationRequestKey::Internal(live_key.clone()),
                    "inc_by",
                )
                .await?,
        ),
        None => None,
    };
    let evidence = format!(
        "mode {mode}: hint at {hint}, Start at {start}, End at {ends:?}; attempt keys {attempts:?}; \
         keys derived from the hint index {:?} and from the index before it {:?}; \
         target inc_by AgentInvocationStarted (index, key) {increments:?}; counter {count}; \
         recovered caller result {recovered:?}",
        IdempotencyKey::derived(&IdempotencyKey::new(caller_key.to_string()), hint),
        IdempotencyKey::derived(
            &IdempotencyKey::new(caller_key.to_string()),
            hint.previous()
        ),
    );
    recovered.with_context(|| evidence.clone())?;
    let increments_for_attempt_key = increments
        .iter()
        .filter(|(_, key)| Some(key) == target_live_key.as_ref())
        .count();
    assert_eq!(
        (increments_for_attempt_key, increments.len(), count),
        (1, 1, 1),
        "(target inc_by AgentInvocationStarted for the attempt's key, all target inc_by \
         AgentInvocationStarted, provider-side counter); {evidence}"
    );
    assert!(
        attempts.iter().all(|attempt| attempt == &live_key),
        "every attempt must carry the key of the original dispatch: {evidence}"
    );
    assert_eq!(
        ends.len(),
        1,
        "the repaired Start must have one End: {evidence}"
    );

    // A fresh invocation continues from the repaired count.
    executor
        .invoke_and_await_agent(&component, &target_id, "inc_by", data_value!(1u64))
        .await?;
    let next = executor
        .invoke_and_await_typed::<u64>(&component, &target_id, "get_value", data_value!())
        .await?;
    assert_eq!(next, 2, "the next fresh invocation must continue from 1");
    Ok(())
}

use super::*;
use golem_common::model::agent::{AgentConfigEntryDto, InvocationFreshnessDisposition};
use golem_common::model::card::ScopeCard;
use golem_common::model::invocation_context::InvocationContextStack;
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

/// Which call reaches the target but never returns to the caller: the call stays pending until the
/// executor is dropped.
#[derive(Clone, Copy)]
enum Hold {
    /// The first target activation, after the target agent exists.
    Activation,
    /// The `inc_by` dispatch at this position, after the target ran its effect.
    Response(usize),
    /// The first schedule, after the target committed its pending invocation.
    Schedule,
}

/// Records the idempotency key of every target activation and every `inc_by` dispatch, and the
/// caller that each of them gives the target, and holds the call selected by `hold`. With
/// `hold_first_cancel`, the first invocation handle cancellation is held the same way after the
/// target commits it.
struct HoldResponseRpc {
    inner: Arc<dyn Rpc>,
    hold: Hold,
    activations: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
    attempts: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
    /// The caller of each target activation (`activation`) and each `inc_by` dispatch (`inc_by`).
    callee_callers: Arc<Mutex<Vec<(&'static str, Caller)>>>,
    effect_applied: Arc<tokio::sync::Notify>,
    hold_first_cancel: bool,
    cancel_results: Arc<Mutex<Vec<bool>>>,
    /// The request key of every schedule.
    schedules: Arc<Mutex<Vec<golem_common::model::InvocationRequestKey>>>,
}

#[async_trait]
impl Rpc for HoldResponseRpc {
    async fn wake_waiter(
        &self,
        waiter: &golem_worker_executor::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        self.inner.wake_waiter(waiter).await
    }

    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &golem_common::model::caller::Caller,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &AuthCtx,
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        let result = self
            .inner
            .invocation_handle(invocation_id, caller, operation, auth)
            .await;
        if operation
            == golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Cancel
        {
            let hold = {
                let mut results = self.cancel_results.lock().unwrap();
                if let Ok(golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess {
                    result:
                        Some(
                            golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_success::Result::Cancelled(
                                cancelled,
                            ),
                        ),
                }) = &result
                {
                    results.push(*cancelled);
                }
                self.hold_first_cancel && results.len() == 1
            };
            if hold {
                self.effect_applied.notify_one();
                std::future::pending::<()>().await;
            }
        }
        result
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
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, golem_service_base::error::worker_executor::WorkerExecutorError>
    {
        self.callee_callers
            .lock()
            .unwrap()
            .push(("activation", caller.clone()));
        let hold = {
            let mut activations = self.activations.lock().unwrap();
            activations.push(Some(idempotency_key.clone()));
            matches!(self.hold, Hold::Activation) && activations.len() == 1
        };
        let demand = self
            .inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await;
        if hold {
            self.effect_applied.notify_one();
            std::future::pending::<()>().await;
        }
        demand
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
        let hold = {
            let mut schedules = self.schedules.lock().unwrap();
            schedules.push(request_key.clone());
            matches!(self.hold, Hold::Schedule) && schedules.len() == 1
        };
        let result = self
            .inner
            .schedule_invocation(
                owned_agent_id,
                expected_fingerprint,
                request_key,
                invocation,
                scheduled_at,
                self_agent_id,
                auth_ctx,
            )
            .await;
        if hold {
            self.effect_applied.notify_one();
            std::future::pending::<()>().await;
        }
        result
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
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        key: Option<IdempotencyKey>,
        freshness: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        self.callee_callers
            .lock()
            .unwrap()
            .push(("activation", callee_caller.clone()));
        let hold = {
            let mut activations = self.activations.lock().unwrap();
            activations.push(key.clone());
            matches!(self.hold, Hold::Activation) && activations.len() == 1
        };
        let demand = self
            .inner
            .create_demand(
                agent,
                method,
                invocation,
                created_by,
                caller,
                env,
                stack,
                callee_caller,
                config,
                auth,
                key,
                freshness,
            )
            .await;
        if hold {
            self.effect_applied.notify_one();
            std::future::pending::<()>().await;
        }
        demand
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
        config: Vec<AgentConfigEntryDto>,
        auth: &AuthCtx,
        card: Option<ScopeCard>,
    ) -> Result<SchemaValue, RpcError> {
        if method == "inc_by" {
            self.callee_callers
                .lock()
                .unwrap()
                .push(("inc_by", callee_caller.clone()));
        }
        let hold = method == "inc_by" && {
            let mut attempts = self.attempts.lock().unwrap();
            attempts.push(key.clone());
            matches!(self.hold, Hold::Response(held) if attempts.len() == held + 1)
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
                callee_caller,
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
                callee_caller,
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
        agent_key!("CancelTester", "held-response-caller"),
        "grow_memory_before_rpc_activation",
        data_value!("held-response-target"),
        0,
        1,
        false,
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
        agent_key!("RpcAuthTester", "held-response-caller"),
        "try_call_counter",
        data_value!("held-response-target"),
        0,
        1,
        false,
    )
    .await
}

/// A root with no idempotency scope gets a random invocation ID, but the child key derives from
/// the ID recorded in the caller's oplog: the recovered root redispatches with the lost key. The
/// repeated root request is a new invocation, so its own call uses another key.
#[test]
#[timeout("3m")]
async fn durable_rpc_of_an_anonymous_root_redispatches_with_the_same_key_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    held_response_restart_case(
        last_unique_id,
        deps,
        fixture,
        agent_key!("RpcAuthTester", "held-response-caller"),
        "try_call_counter",
        data_value!("held-response-target"),
        0,
        2,
        true,
    )
    .await
}

/// `durable_operation_after_rpc_result("awaited-rpc")` calls `inc_by(1)`, grows memory, then calls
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
        agent_key!("CancelTester", "held-response-caller"),
        "durable_operation_after_rpc_result",
        data_value!("held-response-target", "awaited-rpc"),
        1,
        8,
        false,
    )
    .await
}

async fn held_response_restart_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    caller_id: ParsedAgentKey,
    method: &str,
    input: TypedSchemaValue,
    held: usize,
    expected_count: u64,
    anonymous_root: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let callee_callers = Arc::new(Mutex::new(Vec::new()));
    let effect_applied = Arc::new(tokio::sync::Notify::new());
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let attempts = attempts.clone();
            let callee_callers = callee_callers.clone();
            let effect_applied = effect_applied.clone();
            move |rpc| {
                Arc::new(HoldResponseRpc {
                    inner: rpc,
                    hold: Hold::Response(held),
                    activations: Arc::default(),
                    attempts: attempts.clone(),
                    callee_callers: callee_callers.clone(),
                    effect_applied: effect_applied.clone(),
                    hold_first_cancel: false,
                    cancel_results: Arc::default(),
                    schedules: Arc::default(),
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
    let target_id = agent_key!("RpcCounter", "held-response-target");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let root = |executor: &TestWorkerExecutor| {
        if anonymous_root {
            executor.as_caller(AuthCtx::System)
        } else {
            executor.clone()
        }
    };
    let key = IdempotencyKey::fresh();
    let invocation = {
        let executor = root(&executor);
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
    tokio::time::timeout(Duration::from_secs(30), effect_applied.notified()).await?;
    let stored_before_crash = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(
        executor
            .stored_oplog(&caller.agent_id)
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
        Duration::from_secs(30),
        root(&executor)
            .invoke_and_await_agent_with_key(&component, &caller_id, &key, method, input),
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

    let repeated_root_dispatches = if anonymous_root { held + 1 } else { 0 };
    assert_eq!(
        attempts.len(),
        held + 2 + repeated_root_dispatches,
        "{context}"
    );
    assert!(attempts[held].is_some(), "{context}");
    assert_eq!(
        attempts[held + 1],
        attempts[held],
        "the redispatch must reuse the key of the dispatch whose response was lost; {context}"
    );
    assert!(
        attempts[held + 2..]
            .iter()
            .all(|attempt| attempt.is_some() && attempt != &attempts[held]),
        "the repeated root request must dispatch with keys of its own; {context}"
    );
    assert_eq!(
        count, expected_count,
        "the target must apply each effect once; {context}"
    );
    // The redispatch after the restart gives the target the caller of the lost dispatch: the
    // root's caller as the original caller, and the calling agent as the immediate one.
    let callee_callers = callee_callers
        .lock()
        .unwrap()
        .iter()
        .filter(|(kind, _)| *kind == "inc_by")
        .map(|(_, caller)| caller.clone())
        .collect::<Vec<_>>();
    assert_eq!(callee_callers.len(), attempts.len(), "{context}");
    assert_eq!(callee_callers[held + 1], callee_callers[held], "{context}");
    let calling_agent = callers::agent_in(
        caller.agent_id,
        caller_id.agent_type.clone(),
        executor.get_worker_metadata(&caller).await?.fingerprint,
        component.environment_id,
    )
    .immediate;
    for callee_caller in &callee_callers {
        assert!(
            callee_caller.immediate.same_record(&calling_agent),
            "{callee_caller:?}; {context}"
        );
    }
    Ok(())
}

/// The target removes the pending entry of a scheduled invocation, but the caller crashes before
/// the handle's cancellation records its `End`. Recovery repairs the incomplete cancellation in
/// place: the target reports nothing left to cancel and the scheduled invocation never runs.
#[test]
#[timeout("3m")]
async fn committed_scheduled_cancellation_completes_after_caller_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let effect_applied = Arc::new(tokio::sync::Notify::new());
    let cancel_results = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let effect_applied = effect_applied.clone();
            let cancel_results = cancel_results.clone();
            move |rpc| {
                Arc::new(HoldResponseRpc {
                    inner: rpc,
                    hold: Hold::Response(0),
                    activations: Arc::default(),
                    attempts: Arc::default(),
                    callee_callers: Arc::default(),
                    effect_applied: effect_applied.clone(),
                    hold_first_cancel: true,
                    cancel_results: cancel_results.clone(),
                    schedules: Arc::default(),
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
    let server_name = "held-cancellation-target";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller_id = agent_key!("ScheduledInvocationClient", "held-cancellation-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "schedule_at",
            data_value!(server_name.to_string(), due.as_second() as u64, 0u32),
        )
        .await?;
    let scheduled_key = executor
        .attached_agent_status(&target.agent_id)
        .await?
        .pending_invocations
        .iter()
        .find(|pending| pending.not_before.is_some())
        .and_then(|pending| pending.idempotency_key().cloned())
        .expect("the schedule must commit a future pending invocation on the target");

    let key = IdempotencyKey::fresh();
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_id = caller_id.clone();
        let key = key.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &caller_id,
                    &key,
                    "cancel_scheduled",
                    data_value!(),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(30), effect_applied.notified()).await?;
    assert_eq!(*cancel_results.lock().unwrap(), vec![true]);
    invocation.abort();
    let _ = invocation.await;
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides).await?;
    tokio::time::timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            "cancel_scheduled",
            data_value!(),
        ),
    )
    .await??;

    assert_eq!(
        *cancel_results.lock().unwrap(),
        vec![true, false],
        "recovery must repeat the committed cancellation once and find nothing left to cancel"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let cancel_starts = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::invocation::cancel")
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        cancel_starts.len(),
        1,
        "the repair must complete the original Start"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end)
                if end.start_index == cancel_starts[0]))
            .count(),
        1,
        "the cancellation Start must have exactly one End"
    );
    assert!(
        executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .all(|pending| !pending.has_idempotency_key(&scheduled_key))
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &server, "get_global_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0
    );
    Ok(())
}

/// The target commits the pending invocation of a schedule, but the caller crashes before the
/// schedule records its `End`. Recovery repeats the schedule with its recorded request key: the
/// target keeps its one pending invocation, the guest receives that invocation's ID, and the
/// schedule's `Start` gets one `End`.
#[test]
#[timeout("3m")]
async fn committed_schedule_completes_after_caller_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const HOLD_TIMEOUT: Duration = Duration::from_secs(30);
    let context = TestContext::new(last_unique_id);
    let effect_applied = Arc::new(tokio::sync::Notify::new());
    let schedules = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let effect_applied = effect_applied.clone();
            let schedules = schedules.clone();
            move |rpc| {
                Arc::new(HoldResponseRpc {
                    inner: rpc,
                    hold: Hold::Schedule,
                    activations: Arc::default(),
                    attempts: Arc::default(),
                    callee_callers: Arc::default(),
                    effect_applied: effect_applied.clone(),
                    hold_first_cancel: false,
                    cancel_results: Arc::default(),
                    schedules: schedules.clone(),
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
    let server_name = "held-schedule-target";
    let server = agent_key!("ScheduledInvocationServer", server_name);
    let caller_id = agent_key!("ScheduledInvocationClient", "held-schedule-owner");
    let target = executor.start_agent(&component.id, server.clone()).await?;
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    let input = data_value!(server_name.to_string(), due.as_second() as u64, 0u32);
    let scheduled_keys = async |executor: &TestWorkerExecutor| -> anyhow::Result<_> {
        Ok(executor
            .attached_agent_status(&target.agent_id)
            .await?
            .pending_invocations
            .iter()
            .filter(|pending| pending.not_before.is_some())
            .filter_map(|pending| pending.idempotency_key().cloned())
            .collect::<Vec<_>>())
    };

    let key = IdempotencyKey::fresh();
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_id = caller_id.clone();
        let key = key.clone();
        let input = input.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(&component, &caller_id, &key, "schedule_at", input)
                .await
        })
    };
    tokio::time::timeout(HOLD_TIMEOUT, effect_applied.notified()).await?;
    let committed = scheduled_keys(&executor).await?;
    assert_eq!(
        committed.len(),
        1,
        "the target commits the schedule before the caller crashes"
    );
    let stored = executor.stored_oplog(&caller.agent_id).await;
    let stored_start = stored
        .iter()
        .position(|entry| {
            matches!(entry,
            golem_common::model::oplog::OplogEntry::Start { function_name, .. }
                if function_name.to_string() == "golem::rpc::wasm-rpc::schedule")
        })
        .map(|position| OplogIndex::from_u64(OplogIndex::INITIAL.as_u64() + position as u64))
        .expect("the schedule's Start is durable before the target is contacted");
    assert!(
        !stored.iter().any(|entry| matches!(entry,
            golem_common::model::oplog::OplogEntry::End { start_index, .. }
                if *start_index == stored_start)),
        "the crash loses the schedule's End"
    );
    invocation.abort();
    let _ = invocation.await;
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides).await?;
    tokio::time::timeout(
        HOLD_TIMEOUT,
        executor.invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            "schedule_at",
            input,
        ),
    )
    .await??;

    let schedules = schedules.lock().unwrap().clone();
    assert_eq!(
        schedules.len(),
        2,
        "recovery repeats the lost schedule once"
    );
    assert_eq!(
        schedules[1], schedules[0],
        "the repeated schedule reuses the recorded request key"
    );
    assert_eq!(
        scheduled_keys(&executor).await?,
        committed,
        "the target keeps its one pending invocation"
    );
    let id = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "scheduled_invocation_id",
            data_value!(),
        )
        .await?
        .into_typed::<Option<String>>()?
        .expect("the caller keeps the scheduled invocation's ID")
        .parse::<golem_common::model::OwnedInvocationId>()
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        id.id(),
        committed[0],
        "the guest receives the ID of the committed invocation"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let schedule_starts = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::wasm-rpc::schedule")
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        schedule_starts,
        vec![stored_start],
        "the repair completes the original Start"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end)
                if end.start_index == schedule_starts[0]))
            .count(),
        1
    );
    golem_test_framework::dsl::oplog_shape::assert_settled_oplog(&oplog, &[], &[]);
    Ok(())
}

/// `try_call_counter` activates a durable `RpcCounter` target and calls it. The activation creates
/// the target, but the executor stops before the caller receives the activation result, so the
/// caller's activation has no committed `End`. After a restart the caller repeats the activation with
/// the same idempotency key. The target's `Create` entry records its normalized owner key, and the
/// target runs its constructor once.
#[test]
#[timeout("3m")]
async fn durable_rpc_activation_repeats_its_key_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let activations = Arc::new(Mutex::new(Vec::new()));
    let callee_callers = Arc::new(Mutex::new(Vec::new()));
    let created = Arc::new(tokio::sync::Notify::new());
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let activations = activations.clone();
            let callee_callers = callee_callers.clone();
            let created = created.clone();
            move |rpc| {
                Arc::new(HoldResponseRpc {
                    inner: rpc,
                    hold: Hold::Activation,
                    activations: activations.clone(),
                    attempts: Arc::default(),
                    callee_callers: callee_callers.clone(),
                    effect_applied: created.clone(),
                    hold_first_cancel: false,
                    cancel_results: Arc::default(),
                    schedules: Arc::default(),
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
    let caller_id = agent_key!("RpcAuthTester", "held-activation-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let target_id = agent_key!("RpcCounter", "held-activation-target");
    let target = crate::agent::keyed_agent_id(component.environment_id, &target_id);
    let key = IdempotencyKey::fresh();
    // The account that starts the root call, also on its retry.
    let account = callers::account(AccountId::new());
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_id = caller_id.clone();
        let key = key.clone();
        let account = account.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_impl(
                    &component,
                    &caller_id,
                    Some(&key),
                    Some(account),
                    "try_call_counter",
                    data_value!("held-activation-target"),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(30), created.notified()).await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    invocation.abort();
    let _ = invocation.await;
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides).await?;
    tokio::time::timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent_impl(
            &component,
            &caller_id,
            Some(&key),
            Some(account.clone()),
            "try_call_counter",
            data_value!("held-activation-target"),
        ),
    )
    .await??;

    let activations = activations.lock().unwrap().clone();
    assert_eq!(activations.len(), 2, "activation keys: {activations:?}");
    assert!(activations[0].is_some(), "activation keys: {activations:?}");
    assert_eq!(
        activations[1], activations[0],
        "the repaired activation must reuse the key of the activation whose result was lost"
    );
    let create_requests = executor
        .stored_oplog(&target.agent_id)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            golem_common::model::oplog::OplogEntry::Create { parameters, .. } => {
                Some(parameters.create_request)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(create_requests.len(), 1);
    assert_eq!(
        create_requests[0].kind,
        golem_common::model::oplog::CreateRequestKind::GetOrCreate
    );
    assert_eq!(create_requests[0].idempotency_key, activations[0].clone());
    let caller_fingerprint = executor.get_worker_metadata(&caller).await?.fingerprint;
    // Every attempt across the restart gives the target the same caller: the account that
    // started the root call, and the calling agent.
    let expected = Caller {
        immediate: callers::agent_in(
            caller.agent_id,
            caller_id.agent_type.clone(),
            caller_fingerprint,
            caller.environment_id,
        )
        .immediate,
        ..account
    };
    let callee_callers = callee_callers
        .lock()
        .unwrap()
        .iter()
        .filter(|(kind, _)| *kind == "activation")
        .map(|(_, caller)| caller.clone())
        .collect::<Vec<_>>();
    assert!(callee_callers.len() >= 2, "{callee_callers:?}");
    for callee_caller in &callee_callers {
        assert_eq!(callee_caller, &expected);
    }
    assert_eq!(create_requests[0].caller, expected);
    let recorded = executor.recorded_callers(&target.agent_id).await;
    assert!(
        recorded.iter().all(|(_, recorded)| recorded == &expected),
        "{recorded:?}"
    );
    let initializations = executor
        .get_oplog(&target, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(started.invocation, PublicAgentInvocation::AgentInitialization(_)))
        })
        .count();
    assert_eq!(initializations, 1, "the target constructor must run once");
    let count = executor
        .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(count, 1);
    Ok(())
}

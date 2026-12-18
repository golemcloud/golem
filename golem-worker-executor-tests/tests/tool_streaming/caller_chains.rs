// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The caller that agents and tools give the agents and tools they call: the original caller
//! stays, and the calling agent or tool is the immediate caller. The built-in shell never
//! appears as a caller.

use super::external_tool_stdio::{
    ExternalToolSession, StdinClose, start_external_tool_command, stdin_close_request,
    stdout_of_a_successful_run,
};
use super::support::{
    CALLER_AGENT_TYPE, RESTART_CALL_TIMEOUT, RustMiddleware, StreamEvidence, extracted_metadata,
    merge_deployment, reach_awaiting_promise, set_filesystem_access,
};
use super::*;
use async_trait::async_trait;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation, InvocationHandleSuccess,
};
use golem_common::model::agent::{AgentConfigEntryDto, InvocationFreshnessDisposition};
use golem_common::model::caller::Principal;
use golem_common::model::card::ScopeCard;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::host_functions::{
    GolemApiFork, GolemEntityInvoke, GolemRpcWasmRpcInvokeAndAwaitResult,
};
use golem_common::model::oplog::{
    HostPayloadPair, HostRequestGolemRpcInvoke, HostResponseGolemApiFork, PublicParentInvocation,
    PublicParentInvocationId,
};
use golem_common::model::{AgentId, AgentInvocation, OwnedInvocationId};
use golem_common::schema::NamedFieldType;
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, WorkerLogEventStream, poll_until};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::rpc::{Rpc, RpcDemand, RpcError};
use golem_worker_executor::worker::target::ResolvedTarget;
use golem_worker_executor_test_utils::Teardown;
use std::sync::Mutex;
use test_r::{test, timeout};

/// How long after scheduling the cancelled call the test checks that it did not run. The call
/// was due two seconds after it was scheduled.
const CANCELLED_CALL_CHECK_DELAY: Duration = Duration::from_secs(4);

/// How long the test waits between two reads of the counter while the scheduled call runs.
const SCHEDULED_CALL_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// How long the test waits for the call that the restarted executor recovers.
const RECOVERED_CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// The `ToolStreamingCaller` agents of the caller component get the `streaming` provider tools
/// and the built-in `bash` tool, with filesystem access.
async fn deploy_streaming_and_bash(
    executor: &TestWorkerExecutor,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    environment: &TestEnvironmentStateService,
    caller_component: &ComponentDto,
    provider_component: &ComponentDto,
    streaming: &PrecompiledComponent,
    bash: &PrecompiledComponent,
    middleware: Option<(&RustMiddleware, &[&str])>,
) -> anyhow::Result<()> {
    let mut deployment: Option<ToolDeploymentState> = None;
    // The streaming tools run in the provider component that the tests read: a second stored
    // copy would also hold the provider's agent types, and calls could reach either copy.
    for (component, package, stored) in [
        (
            streaming,
            "golem-it:tool-streaming-rust-provider",
            Some(provider_component),
        ),
        (bash, "golem:bash", None),
    ] {
        let provider = match stored {
            Some(stored) => stored.clone(),
            None => {
                executor
                    .component_dep(&context.default_environment_id, component)
                    .store()
                    .await?
            }
        };
        let metadata = extracted_metadata(deps, &component.wasm_name).await?;
        let mut next = ToolDeployment::new(context.account_id, &provider)
            .tools(metadata.tools)
            .filesystem_access("capable-streaming", ToolFilesystemAccess::Allowed)
            .bound_to(CALLER_AGENT_TYPE);
        // The registry marks the built-in `bash` release as the shell.
        if package == "golem:bash" {
            next = next.shell("bash");
        }
        let next = next.build();
        match deployment.as_mut() {
            Some(current) => merge_deployment(current, next),
            None => deployment = Some(next),
        }
    }
    let mut deployment = deployment.unwrap();
    set_filesystem_access(&mut deployment, ToolFilesystemAccess::Allowed);
    if let Some((middleware, names)) = middleware {
        middleware.install(&mut deployment, "streaming", names);
    }
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    Ok(())
}

struct ChainHarness {
    executor: TestWorkerExecutor,
    context: TestContext,
    caller_component: ComponentDto,
    provider_component: ComponentDto,
}

impl ChainHarness {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        streaming: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        bash: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        Self::start_with(
            last_unique_id,
            deps,
            streaming,
            caller,
            bash,
            TestExecutorOverrides::default(),
        )
        .await
    }

    /// Call-chain tools may call agents, but cannot fork their owning agent.
    async fn start_with(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        streaming: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        bash: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        Self::start_inner(
            last_unique_id,
            deps,
            streaming,
            caller,
            bash,
            overrides,
            &[],
        )
        .await
    }

    /// As [`ChainHarness::start`], with a chain of the Rust middlewares `middlewares`, outermost
    /// first, around the `streaming` tool.
    async fn start_with_middleware(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        streaming: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        bash: &PrecompiledComponent,
        middlewares: &[&str],
    ) -> anyhow::Result<Self> {
        Self::start_inner(
            last_unique_id,
            deps,
            streaming,
            caller,
            bash,
            TestExecutorOverrides::default(),
            middlewares,
        )
        .await
    }

    async fn start_inner(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        streaming: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        bash: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
        middlewares: &[&str],
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let environment = Arc::new(TestEnvironmentStateService::default());
        let executor = start_with_overrides(
            deps,
            &context,
            overrides.with_environment_state(&environment),
        )
        .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .update_agent_provision_config(CALLER_AGENT_TYPE, |config| {
                config.initial_permissions.lower_bound.negative.push(
                    parse_polymorphic_permission("agent(?agent) @ * : fork :")
                        .expect("valid self-fork denial"),
                );
            })
            .store()
            .await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, streaming)
            .store()
            .await?;
        let middleware = if middlewares.is_empty() {
            None
        } else {
            Some(
                RustMiddleware::store(
                    &executor,
                    &context.default_environment_id,
                    deps,
                    "golem-it:tool-streaming-rust-middleware",
                )
                .await?,
            )
        };
        deploy_streaming_and_bash(
            &executor,
            deps,
            &context,
            &environment,
            &caller_component,
            &provider_component,
            streaming,
            bash,
            middleware
                .as_ref()
                .map(|middleware| (middleware, middlewares)),
        )
        .await?;
        Ok(Self {
            executor,
            context,
            caller_component,
            provider_component,
        })
    }

    /// The agent `ToolStreamingCaller(name)` of the caller component.
    fn agent(&self, name: &str) -> OwnedAgentId {
        self.executor
            .keyed_agent_id(
                self.context.default_environment_id,
                &agent_key!(CALLER_AGENT_TYPE, name),
            )
            .expect("a valid agent key")
    }

    /// The agent `CallerReport(name)` of the provider component.
    fn report_agent(&self, name: &str) -> OwnedAgentId {
        self.executor
            .keyed_agent_id(
                self.context.default_environment_id,
                &agent_key!("CallerReport", name),
            )
            .expect("a valid agent key")
    }

    /// The agent `ToolStreamingCaller(..)` as the executor records it when it makes a call.
    async fn agent_principal(&self, agent: &OwnedAgentId) -> anyhow::Result<Principal> {
        let fingerprint: AgentFingerprint =
            self.executor.get_worker_metadata(agent).await?.fingerprint;
        Ok(callers::agent_in(
            agent.agent_id,
            AgentTypeName(CALLER_AGENT_TYPE.to_string()),
            fingerprint,
            self.context.default_environment_id,
        )
        .immediate)
    }

    fn streaming_tool(&self) -> Principal {
        callers::tool_principal(self.context.default_environment_id, "streaming")
    }

    /// Runs `streaming run <mode>` from the agent `name` as `caller` and returns what the tool
    /// wrote to stdout.
    async fn run_mode(&self, name: &str, caller: &Caller, mode: &str) -> anyhow::Result<String> {
        let evidence: StreamEvidence = self
            .executor
            .invoke_and_await_agent_as_caller(
                &self.caller_component,
                &agent_key!(CALLER_AGENT_TYPE, name),
                caller.clone(),
                "collect",
                data_value!(mode, Vec::<u8>::new(), 1u32),
            )
            .await?
            .into_typed()?;
        assert_eq!(evidence.completion, "ok", "{mode}: {evidence:?}");
        Ok(String::from_utf8(evidence.output)?)
    }

    /// The `count` of the agent `CallerReport(name)` of the provider component.
    async fn report_count(&self, name: &str) -> anyhow::Result<u32> {
        self.executor
            .invoke_and_await_agent(
                &self.provider_component,
                &agent_key!("CallerReport", name),
                "count",
                data_value!(),
            )
            .await?
            .into_typed::<u32>()
    }
}

/// The callers that the tool invocations of `streaming` recorded in their `Start`, in order.
fn tool_start_callers(recorded: Vec<(String, Caller)>) -> Vec<Caller> {
    recorded
        .into_iter()
        .filter(|(name, _)| name == "entity streaming")
        .map(|(_, caller)| caller)
        .collect()
}

/// One `report_and_bump` dispatch: its idempotency key and the caller that it gives the target.
type Dispatch = (Option<IdempotencyKey>, Caller);

/// Forwards every call and, once the first `report_and_bump` call has run on its target, never
/// returns its answer to the caller: the call stays pending until the executor is dropped.
struct HoldReportAnswerRpc {
    inner: Arc<dyn Rpc>,
    /// Every `report_and_bump` dispatch, in order.
    dispatches: Arc<Mutex<Vec<Dispatch>>>,
    answer_held: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Rpc for HoldReportAnswerRpc {
    async fn wake_waiter(
        &self,
        waiter: &golem_worker_executor::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), golem_service_base::error::worker_executor::WorkerExecutorError> {
        self.inner.wake_waiter(waiter).await
    }

    async fn invocation_handle(
        &self,
        invocation_id: &OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError> {
        self.inner
            .invocation_handle(invocation_id, caller, ancestors, operation, auth)
            .await
    }

    async fn schedule_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        request_key: InvocationRequestKey,
        invocation: AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &AgentId,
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

    async fn create_demand(
        &self,
        target: ResolvedTarget,
        method_name: &str,
        invocation: Option<InvocationStart>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError> {
        self.inner
            .create_demand(
                target,
                method_name,
                invocation,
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
                freshness_disposition,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
    ) -> Result<SchemaValue, RpcError> {
        let hold = method_name == "report_and_bump" && {
            let mut dispatches = self.dispatches.lock().unwrap();
            dispatches.push((idempotency_key.clone(), caller.clone()));
            dispatches.len() == 1
        };
        let result = self
            .inner
            .invoke_and_await(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
            )
            .await;
        if hold && result.is_ok() {
            self.answer_held.notify_one();
            std::future::pending::<()>().await;
        }
        result
    }

    async fn invoke(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError> {
        self.inner
            .invoke(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
            )
            .await
    }
}

fn with_immediate(caller: &Caller, immediate: Principal) -> Caller {
    Caller {
        immediate,
        ..caller.clone()
    }
}

/// U calls agent A, A calls tool T through its generated client, and T calls agent B: T sees U
/// and A, and B sees U and T. The records say the same.
#[test]
#[timeout("3m")]
async fn a_chain_keeps_the_original_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let user = callers::account(AccountId::new());
    let a = harness.agent("chain-a");

    let tool_view = harness.run_mode("chain-a", &user, "caller").await?;
    let a_principal = harness.agent_principal(&a).await?;
    let tool_caller = with_immediate(&user, a_principal);
    assert_eq!(tool_view, callers::caller_text(&tool_caller));

    let agent_view = harness
        .run_mode("chain-a", &user, "call-agent:chain-b")
        .await?;
    let agent_caller = with_immediate(&user, harness.streaming_tool());
    assert_eq!(agent_view, callers::caller_text(&agent_caller));

    // The calling agent recorded the tool's caller in the tool invocation's `Start`, and the
    // agent that the tool called recorded its own caller.
    let tool_starts = tool_start_callers(harness.executor.recorded_callers(&a.agent_id).await);
    assert_eq!(tool_starts, [tool_caller.clone(), tool_caller]);
    let b = harness.report_agent("chain-b");
    let recorded = harness.executor.recorded_callers(&b.agent_id).await;
    assert!(
        recorded.iter().any(|(name, _)| name == "report"),
        "{recorded:?}"
    );
    for (name, recorded) in recorded {
        assert_eq!(recorded, agent_caller, "{name}");
    }

    // The tool body runs in the `collect` invocation of A that called the tool, so B's
    // invocations name that invocation as their parent, not the tool.
    let a_oplog = harness.executor.get_oplog(&a, OplogIndex::INITIAL).await?;
    let calling = started_parents(&a_oplog)
        .into_iter()
        .filter(|(operation, _, _)| operation == "collect")
        .map(|(_, invocation_id, _)| invocation_id)
        .next_back()
        .expect("A started collect");
    let expected = Some(PublicParentInvocation::Invocation(
        PublicParentInvocationId {
            invocation_id: format!("{}.{calling}", a.agent_id),
        },
    ));
    let b_starts = started_parents(&harness.executor.get_oplog(&b, OplogIndex::INITIAL).await?);
    assert!(
        b_starts
            .iter()
            .any(|(operation, _, _)| operation == "report"),
        "{b_starts:?}"
    );
    for (operation, _, parent) in b_starts {
        assert_eq!(parent, expected, "{operation}");
    }
    Ok(())
}

/// An invocation of A leaves a task and settles. Another invocation of A wakes the task and
/// stays open while the task calls tool T, and T calls agent B. B names the invocation that left
/// the task as its parent, the invocation whose numbering the tool call takes, not the open
/// invocation that woke the task.
#[test]
#[timeout("3m")]
async fn a_late_tasks_tool_call_names_the_settled_invocation_as_the_parent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let late = LateToolCall::leave(last_unique_id, deps, streaming, caller, bash).await?;

    let (woken, b_starts) = tokio::join!(late.wake(), late.b_starts_then_release());

    late.check_b_names_the_settled_invocation(woken, b_starts)
}

/// As above, but A crashes after T's `Start` and before T's body runs. Replay starts T again from
/// its recorded `Start`, and the replayed late task gives T the same parent: the settled
/// invocation, not the open invocation that woke the task.
#[test]
#[timeout("3m")]
async fn a_late_tasks_tool_call_replayed_after_a_crash_names_the_settled_invocation_as_the_parent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let late = LateToolCall::leave(last_unique_id, deps, streaming, caller, bash).await?;
    let mut body = late
        .harness
        .executor
        .gate_next_entity_body_start(&late.a.agent_id);

    let crashed_then_reported = async {
        within(
            SETTLE_TIMEOUT,
            "T's body to reach its start gate",
            body.entered(),
        )
        .await?;
        late.harness.executor.simulated_crash(&late.a).await?;
        drop(body);
        late.b_starts_then_release().await
    };
    let (woken, b_starts) = tokio::join!(late.wake(), crashed_then_reported);

    late.check_b_names_the_settled_invocation(woken, b_starts)
}

/// Agent A after an invocation of A left a task that calls tool T with mode
/// `call-agent:late-tool-b` once it is woken, and settled.
struct LateToolCall {
    harness: ChainHarness,
    user: Caller,
    a: OwnedAgentId,
    /// The settled invocation that left the task.
    leaving: InvocationId,
    /// The promise that keeps the waking invocation open.
    release: golem_common::schema::SchemaValue,
    release_id: PromiseId,
}

impl LateToolCall {
    async fn leave(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        streaming: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        bash: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
        let user = callers::account(AccountId::new());
        let a = harness.agent("late-tool-a");
        let left: String = harness
            .executor
            .invoke_and_await_agent_as_caller(
                &harness.caller_component,
                &Self::key(),
                user.clone(),
                "leave_tool_call_until_woken",
                data_value!("call-agent:late-tool-b"),
            )
            .await?
            .into_typed()?;
        assert_eq!(left, "left");
        let leaving = poll_until(
            SETTLE_TIMEOUT,
            SCHEDULED_CALL_POLL_INTERVAL,
            "the invocation that left the task to settle",
            || async {
                let oplog = harness.executor.get_oplog(&a, OplogIndex::INITIAL).await?;
                let leaving = started_parents(&oplog)
                    .into_iter()
                    .find(|(operation, _, _)| operation == "leave_tool_call_until_woken")
                    .map(|(_, invocation_id, _)| invocation_id);
                let settled = leaving.filter(|invocation_id| {
                    oplog.iter().any(|entry| {
                        matches!(&entry.entry, PublicOplogEntry::AgentInvocationSettled(settled)
                            if settled.invocation_id == *invocation_id)
                    })
                });
                Ok(settled.ok_or_else(|| format!("{leaving:?}")))
            },
        )
        .await?;
        let release = harness
            .executor
            .invoke_and_await_agent(
                &harness.caller_component,
                &Self::key(),
                "native_veto_gate",
                data_value!(),
            )
            .await?
            .into_return_value()
            .expect("a promise");
        let release_id = PromiseId::from_value(&release)?;
        Ok(Self {
            harness,
            user,
            a,
            leaving,
            release,
            release_id,
        })
    }

    fn key() -> golem_common::model::agent::ParsedAgentKey {
        agent_key!(CALLER_AGENT_TYPE, "late-tool-a")
    }

    /// Wakes the task. The waking invocation waits for the release promise, so it is open while
    /// the task calls the tool. Returns how many tasks it woke.
    async fn wake(&self) -> anyhow::Result<u32> {
        self.harness
            .executor
            .invoke_and_await_agent_as_caller(
                &self.harness.caller_component,
                &Self::key(),
                self.user.clone(),
                "wake_late_tool_calls_and_wait",
                crate::raw_params(vec![self.release.clone()]),
            )
            .await?
            .into_typed()
    }

    /// Waits until T calls B, then completes the release promise. Returns the operation, the
    /// invocation ID and the parent of each invocation that B started.
    async fn b_starts_then_release(
        &self,
    ) -> anyhow::Result<Vec<(String, InvocationId, Option<PublicParentInvocation>)>> {
        let b = self.harness.report_agent("late-tool-b");
        let b_starts = poll_until(
            SETTLE_TIMEOUT,
            SCHEDULED_CALL_POLL_INTERVAL,
            "the late task's tool to call B",
            || async {
                // B does not exist until the tool calls it.
                let oplog = match self
                    .harness
                    .executor
                    .get_oplog(&b, OplogIndex::INITIAL)
                    .await
                {
                    Ok(oplog) => oplog,
                    Err(error) => return Ok(Err(error.to_string())),
                };
                let starts = started_parents(&oplog);
                if starts.iter().any(|(operation, _, _)| operation == "report") {
                    Ok(Ok(starts))
                } else {
                    Ok(Err(format!("{starts:?}")))
                }
            },
        )
        .await;
        self.harness
            .executor
            .complete_promise(
                &self.harness.context.default_environment_id,
                &self.release_id,
                vec![],
            )
            .await?;
        b_starts
    }

    fn check_b_names_the_settled_invocation(
        &self,
        woken: anyhow::Result<u32>,
        b_starts: anyhow::Result<Vec<(String, InvocationId, Option<PublicParentInvocation>)>>,
    ) -> anyhow::Result<()> {
        assert_eq!(woken?, 1);
        let expected = Some(PublicParentInvocation::Invocation(
            PublicParentInvocationId {
                invocation_id: format!("{}.{}", self.a.agent_id, self.leaving),
            },
        ));
        for (operation, _, parent) in b_starts? {
            assert_eq!(parent, expected, "{operation}");
        }
        Ok(())
    }
}

/// The operation, the invocation ID and the recorded parent of each agent invocation that
/// `oplog` starts; `constructor` for an agent initialization.
fn started_parents(
    oplog: &[PublicOplogEntryWithIndex],
) -> Vec<(String, InvocationId, Option<PublicParentInvocation>)> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentInitialization(init) => Some((
                    "constructor".to_string(),
                    init.invocation_id,
                    init.parent_invocation.clone(),
                )),
                PublicAgentInvocation::AgentMethodInvocation(method) => Some((
                    method.method_name.clone(),
                    method.invocation_id,
                    method.parent_invocation.clone(),
                )),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// A tool's start-up code runs while the tool's Store starts the component, under the tool's
/// invocation. It reads the tool call's caller, the same caller that the tool's body reads: the
/// user as the original caller and the calling agent as the immediate caller. The provider is
/// built with Rust 1.100 or newer, which runs its constructors while the component starts.
#[test]
#[timeout("3m")]
async fn a_tools_start_up_code_reads_the_tool_calls_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let user = callers::account(AccountId::new());
    let a = harness.agent("start-up-a");

    let view = harness
        .run_mode("start-up-a", &user, "start-up-caller")
        .await?;
    let a_principal = harness.agent_principal(&a).await?;
    let tool_caller = callers::caller_text(&with_immediate(&user, a_principal));
    assert_eq!(view, format!("{tool_caller}\n{tool_caller}"));
    Ok(())
}

/// A middleware's start-up code runs while the middleware's Store starts the component, under the
/// tool call's invocation. Its calls carry the same identity as the calls of the middleware's body:
/// the user as the original caller and the wrapped tool as the immediate caller. Each of the two
/// calls creates a report agent, which records the caller of its creation. The middleware is built
/// with Rust 1.100 or newer, which runs its constructors while the component starts.
#[test]
#[timeout("3m")]
async fn a_middlewares_start_up_code_calls_out_as_the_wrapped_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The Rust middleware component calls out only in the Stores of this agent.
    const AGENT: &str = "middleware-outgoing-identity";
    let harness = ChainHarness::start_with_middleware(
        last_unique_id,
        deps,
        streaming,
        caller,
        bash,
        &["outgoing-identity-probe"],
    )
    .await?;
    let user = callers::account(AccountId::new());

    harness.run_mode(AGENT, &user, "caller").await?;

    let expected = with_immediate(&user, harness.streaming_tool());
    for report in [format!("{AGENT}-start-up"), format!("{AGENT}-body")] {
        let recorded = harness
            .executor
            .recorded_callers(&harness.report_agent(&report).agent_id)
            .await;
        let created = recorded
            .iter()
            .find(|(operation, _)| operation == "create")
            .map(|(_, caller)| caller);
        assert_eq!(created, Some(&expected), "{report}: {recorded:?}");
    }
    Ok(())
}

/// A task of a tool's body creates another agent after the body returned its result. The call
/// keeps the tool call's caller: the user as the original caller and the tool as the immediate
/// caller. This guard also passes without the caller leaving with the tool's invocation: the
/// executor runs such a task only until its first pending call, before the call's caller is
/// removed, and then disposes of the returned Store and drops that call.
#[test]
#[timeout("3m")]
async fn a_tools_task_after_the_result_calls_out_with_the_tool_calls_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let user = callers::account(AccountId::new());

    let view = harness
        .run_mode("late-a", &user, "late-create-agent:late-b")
        .await?;
    assert_eq!(view, "started");

    let b = harness.report_agent("late-b");
    let recorded = poll_until(
        SETTLE_TIMEOUT,
        SCHEDULED_CALL_POLL_INTERVAL,
        "the late call to create its agent",
        || async {
            let recorded = harness.executor.recorded_callers(&b.agent_id).await;
            if recorded.iter().any(|(name, _)| name == "create") {
                Ok(Ok(recorded))
            } else {
                Ok(Err(format!("{recorded:?}")))
            }
        },
    )
    .await?;
    let expected = with_immediate(&user, harness.streaming_tool());
    for (name, recorded) in recorded {
        assert_eq!(recorded, expected, "{name}");
    }
    Ok(())
}

/// A tool call's caller belongs to the tool's entity invocation until the tool's Store removes the
/// invocation. The body returned, and the Store prepares its parent end: it still holds the caller
/// of the call, the user as the original caller and the calling agent as the immediate caller.
/// Once the Store removed the invocation, it holds no caller.
#[test]
#[timeout("3m")]
async fn a_tools_caller_leaves_with_its_entity_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let user = callers::account(AccountId::new());
    let a = harness.agent("scope-removal-a");
    let mut removals = harness.executor.probe_entity_scope_removal(&a.agent_id);

    harness.run_mode("scope-removal-a", &user, "caller").await?;

    let removal = tokio::time::timeout(SETTLE_TIMEOUT, removals.recv())
        .await?
        .expect("the tool's Store removes its entity invocation");
    let a_principal = harness.agent_principal(&a).await?;
    assert_eq!(
        removal.caller_before,
        Some(with_immediate(&user, a_principal))
    );
    assert_eq!(removal.caller_after, None);
    Ok(())
}

/// Agent A runs `bash`, and `bash` runs tool T: T sees A as the immediate caller, never the
/// shell.
#[test]
#[timeout("3m")]
async fn a_command_of_an_agents_shell_is_a_call_of_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let user = callers::account(AccountId::new());
    let a = harness.agent("shell-a");

    let output: String = harness
        .executor
        .invoke_and_await_agent_as_caller(
            &harness.caller_component,
            &agent_key!(CALLER_AGENT_TYPE, "shell-a"),
            user.clone(),
            "run_bash",
            data_value!("streaming run caller"),
        )
        .await?
        .into_typed()?;
    let a_principal = harness.agent_principal(&a).await?;
    assert_eq!(
        output,
        callers::caller_text(&with_immediate(&user, a_principal))
    );
    Ok(())
}

/// What one `bash run` call wrote to each stream, and its exit code.
#[derive(Debug, FromSchema)]
struct BashOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: u8,
}

/// Agent A runs `bash`, and `bash` runs tool T, which writes a first piece to stdout and to
/// stderr and then waits at a gate: A has both pieces while T waits. Once the gate opens, A has
/// every byte of both streams, unchanged, and the status of T.
#[test]
#[timeout("3m")]
async fn a_command_of_an_agents_shell_streams_its_output_to_the_agent_as_it_writes_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The pieces that the `live-gate` mode of T writes before its gate: no newline, one ends
    // inside a colour escape, and the other in a byte that is not UTF-8.
    const FIRST_STDOUT: &[u8] = b"\x1b[3";
    const FIRST_STDERR: &[u8] = b"warn \xff";

    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "live-shell");
    let worker = harness
        .executor
        .start_agent_with(
            &harness.caller_component.id,
            agent_id.clone(),
            checkpoints.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let mut output = harness
        .executor
        .make_worker_log_event_stream(&worker)
        .await?;
    let call = harness.executor.spawn_invoke_and_await(
        &harness.caller_component,
        &agent_id,
        "run_bash_live",
        data_value!("streaming dual-reconstruct live-gate"),
    );

    let gate = reach_awaiting_promise(
        &mut checkpoints,
        &harness.executor,
        &worker.agent_id,
        "bash-live-first",
    )
    .await?;
    // A logs what has arrived after each chunk. The gate stays closed until A has both pieces,
    // so output held back until T ends never shows this line.
    output
        .wait_for_stdout(
            &format!("bash so far: stdout={FIRST_STDOUT:?} stderr={FIRST_STDERR:?}\n"),
            GATE_TIMEOUT,
        )
        .await?;
    harness
        .executor
        .complete_promise_at(&worker, gate.oplog_index)
        .await?;

    let ran: BashOutput = call.await??.into_typed()?;
    assert_eq!(ran.stdout, b"\x1b[31mred\x1b[0m \xfe\n");
    // The stderr of T comes first, then what bash writes about the call: the error's name and
    // its payload as JSON, where a `u64` is a string.
    assert_eq!(ran.stderr, b"warn \xff\ntool error: declared: \"0\"\n");
    assert_eq!(ran.exit_code, 7, "the status of the error that T declares");
    Ok(())
}

/// Tool T runs `bash`, and `bash` runs tool T again: the inner T sees the outer T as the
/// immediate caller, not the agent that hosts both.
#[test]
#[timeout("3m")]
async fn a_command_of_a_tools_shell_is_a_call_of_the_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let user = callers::account(AccountId::new());

    let output = harness
        .run_mode("shell-t", &user, "bash:streaming run caller")
        .await?;
    assert_eq!(
        output,
        callers::caller_text(&with_immediate(&user, harness.streaming_tool()))
    );
    Ok(())
}

/// A user starts `bash` on agent A from outside, as `golem ssh` does, and `bash` runs tool T: T
/// sees the user as the original caller and A as the immediate one.
#[test]
#[timeout("3m")]
async fn a_command_of_a_shell_started_on_an_agent_is_a_call_of_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    // The live session calls as the account of the test context.
    let user = callers::account(harness.context.account_id);
    let a = harness
        .executor
        .start_agent(
            &harness.caller_component.id,
            agent_key!(CALLER_AGENT_TYPE, "ssh-a"),
        )
        .await?;
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(
            // The canonical input of `bash run`: the positional script, then the options.
            [
                ("script", SchemaType::string()),
                ("cwd", SchemaType::string()),
                ("timeout", SchemaType::u32()),
            ]
            .into_iter()
            .map(|(name, body)| NamedFieldType {
                name: name.to_string(),
                body,
                metadata: Default::default(),
            })
            .collect(),
        )),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String("streaming run caller".to_string()),
                SchemaValue::String(String::new()),
                SchemaValue::U32(60),
            ],
        },
    );
    // `bash run` streams its stdout and stderr, so the call attaches both, as `golem ssh` does.
    let ExternalToolSession {
        sender,
        mut responses,
        accepted,
    } = start_external_tool_command(
        &harness.executor,
        &harness.context,
        &a.agent_id,
        "bash",
        "run",
        input,
        true,
    )
    .await?;
    sender
        .send(stdin_close_request(&accepted, StdinClose::End))
        .await?;
    // Both output streams arrive here; a clean run writes nothing to stderr.
    let output = stdout_of_a_successful_run(&mut responses, "the bash run").await?;
    let a_principal = harness.agent_principal(&a).await?;
    assert_eq!(
        String::from_utf8(output)?,
        callers::caller_text(&with_immediate(&user, a_principal))
    );
    Ok(())
}

/// Tool T schedules a call on agent B and cancels it: the call never runs. A call that T
/// schedules and does not cancel runs.
#[test]
#[timeout("3m")]
async fn a_tool_cancels_the_call_that_it_scheduled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = ChainHarness::start(last_unique_id, deps, streaming, caller, bash).await?;
    let user = callers::account(AccountId::new());

    assert_eq!(
        harness
            .run_mode("scheduler-a", &user, "schedule-and-cancel-bump:scheduled-b")
            .await?,
        "cancelled"
    );
    tokio::time::sleep(CANCELLED_CALL_CHECK_DELAY).await;
    assert_eq!(
        harness.report_count("scheduled-b").await?,
        0,
        "the cancelled call ran"
    );

    assert_eq!(
        harness
            .run_mode("scheduler-a", &user, "schedule-bump:scheduled-b")
            .await?,
        "scheduled"
    );
    poll_until(
        SETTLE_TIMEOUT,
        SCHEDULED_CALL_POLL_INTERVAL,
        "the scheduled call to run",
        || async {
            match harness.report_count("scheduled-b").await? {
                0 => Ok(Err("count: 0".to_string())),
                _ => Ok(Ok(())),
            }
        },
    )
    .await?;
    assert_eq!(harness.report_count("scheduled-b").await?, 1);
    Ok(())
}

/// U calls agent A, A calls tool T, and T calls agent B, but B's answer never reaches T: the
/// executor is rebuilt while it is held. A and T are rebuilt from the oplog, T calls B again with
/// the key of the lost call, and every call keeps the caller it had: T sees U and A, B sees U and
/// T, the records are unchanged, and B's effect runs once.
#[test]
#[timeout("5m")]
async fn a_restart_inside_the_tool_chain_keeps_every_recorded_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    recover_tool_rpc(last_unique_id, deps, streaming, caller, bash, false).await
}

#[test]
#[timeout("5m")]
async fn tool_rpc_repair_after_denied_fork_reuses_key_and_applies_effect_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] streaming: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("bash")] bash: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    recover_tool_rpc(last_unique_id, deps, streaming, caller, bash, true).await
}

async fn recover_tool_rpc(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    streaming: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    bash: &PrecompiledComponent,
    denied_fork: bool,
) -> anyhow::Result<()> {
    let mode = if denied_fork {
        "call-agent-bump-after-denied-fork:chain-b"
    } else {
        "call-agent-bump:chain-b"
    };
    let dispatches = Arc::new(Mutex::new(Vec::new()));
    let answer_held = Arc::new(tokio::sync::Notify::new());
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let dispatches = dispatches.clone();
            let answer_held = answer_held.clone();
            move |rpc| {
                Arc::new(HoldReportAnswerRpc {
                    inner: rpc,
                    dispatches: dispatches.clone(),
                    answer_held: answer_held.clone(),
                })
            }
        })),
        ..Default::default()
    };
    let mut harness =
        ChainHarness::start_with(last_unique_id, deps, streaming, caller, bash, overrides).await?;
    let user = callers::account(AccountId::new());
    let a = harness.agent("chain-a");
    let key = IdempotencyKey::fresh();
    let mut call = tokio::spawn(invoke_chain(
        harness.executor.clone(),
        harness.caller_component.clone(),
        key.clone(),
        user.clone(),
        mode,
    ));
    tokio::select! {
        held = within(RESTART_CALL_TIMEOUT, "the held report_and_bump answer", answer_held.notified()) => held?,
        result = &mut call => anyhow::bail!("caller returned before a successful reply was held: {result:?}"),
    }

    let lost = records_before_the_answer_is_lost(&harness, &user, &dispatches, denied_fork).await?;

    call.abort();
    let _ = call.await;
    harness
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    assert_rpc_incomplete(
        &harness.executor.get_oplog(&a, OplogIndex::INITIAL).await?,
        lost.rpc_start,
    );
    harness.executor = harness.executor.restart(Teardown::Drop).await?;

    the_recovered_call_keeps_every_caller(&harness, &key, &user, mode, &dispatches, lost).await
}

/// Calls `collect` of `ToolStreamingCaller(chain-a)` with `mode`, under `key`, as `user`.
async fn invoke_chain(
    executor: TestWorkerExecutor,
    component: ComponentDto,
    key: IdempotencyKey,
    user: Caller,
    mode: &'static str,
) -> anyhow::Result<AgentResult> {
    executor
        .invoke_and_await_agent_impl(
            &component,
            &agent_key!(CALLER_AGENT_TYPE, "chain-a"),
            Some(&key),
            Some(user),
            "collect",
            data_value!(mode, Vec::<u8>::new(), 1u32),
        )
        .await
}

/// What the agents recorded while the answer of B is held, before the restart.
struct LostAnswer {
    tool_caller: Caller,
    agent_caller: Caller,
    tool_starts_before: Vec<Caller>,
    b_before: Vec<(String, Caller)>,
    live_key: IdempotencyKey,
    request_key: InvocationRequestKey,
    target_invocation_id: InvocationId,
    fork_starts: Vec<(OplogIndex, Option<OplogIndex>)>,
    rpc_starts: Vec<(OplogIndex, Option<OplogIndex>)>,
    rpc_start: OplogIndex,
}

/// B has run its effect and recorded its caller, and A has recorded the tool's caller in the
/// tool invocation's `Start`, before the answer is lost. The RPC of the tool has no terminal.
async fn records_before_the_answer_is_lost(
    harness: &ChainHarness,
    user: &Caller,
    dispatches: &Mutex<Vec<Dispatch>>,
    denied_fork: bool,
) -> anyhow::Result<LostAnswer> {
    let a = harness.agent("chain-a");
    let b = harness.report_agent("chain-b");
    let a_principal = harness.agent_principal(&a).await?;
    let tool_caller = with_immediate(user, a_principal);
    let agent_caller = with_immediate(user, harness.streaming_tool());
    let tool_starts_before =
        tool_start_callers(harness.executor.recorded_callers(&a.agent_id).await);
    let b_before = harness.executor.recorded_callers(&b.agent_id).await;
    assert!(!tool_starts_before.is_empty());
    assert!(
        tool_starts_before
            .iter()
            .all(|caller| *caller == tool_caller),
        "{tool_starts_before:?}"
    );
    assert!(
        b_before.iter().any(|(name, _)| name == "report_and_bump"),
        "{b_before:?}"
    );

    let live_key = dispatches.lock().unwrap()[0]
        .0
        .clone()
        .expect("original RPC has a key");
    let request_key = InvocationRequestKey::Internal(live_key.clone());
    let target_invocation_id = harness
        .executor
        .finalized_invocation_key(&b.agent_id, &request_key, "report_and_bump")
        .await?;
    let target_before = harness.executor.get_oplog(&b, OplogIndex::INITIAL).await?;
    assert_eq!(target_before.count_of(|entry| matches!(entry,
        PublicOplogEntry::AgentInvocationFinished(finished) if finished.invocation_id == target_invocation_id
    )), 1, "the callee must finish before shutdown");

    let caller_before = harness.executor.get_oplog(&a, OplogIndex::INITIAL).await?;
    let (fork_starts, rpc_starts) = fork_and_report_rpc_starts(&caller_before, &b, &request_key);
    let &[(rpc_start, tool_start)] = rpc_starts.as_slice() else {
        panic!("expected one report_and_bump Start, got {rpc_starts:?}");
    };
    assert!(caller_before.iter().any(|entry| {
        Some(entry.oplog_index) == tool_start
            && matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == GolemEntityInvoke::FQFN)
            && matches!(&entry.attribution, PublicOplogEntryAttribution::Entity(context)
                if context.invocation.entity.kind == PublicAgentEntityKind::Tool
                    && context.invocation.entity.name == "streaming")
    }), "the RPC parent must be the streaming tool Start");
    if denied_fork {
        let &[(fork_start, fork_parent)] = fork_starts.as_slice() else {
            panic!("expected one denied fork Start, got {fork_starts:?}");
        };
        assert_eq!(fork_parent, tool_start);
        assert!(caller_before.iter().any(|entry| entry.oplog_index < rpc_start
            && matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == fork_start
                && end.response.as_ref().is_some_and(|response| {
                    HostResponseGolemApiFork::from_value(response.value())
                        .is_ok_and(|response| response.result == Err("agent operation permission denied".to_string())
                            && response.forked_agent_id.is_none())
                }))), "the denied fork must finish without a target before the RPC starts");
    } else {
        assert!(fork_starts.is_empty(), "the control must not fork");
    }
    assert_rpc_incomplete(&caller_before, rpc_start);
    Ok(LostAnswer {
        tool_caller,
        agent_caller,
        tool_starts_before,
        b_before,
        live_key,
        request_key,
        target_invocation_id,
        fork_starts,
        rpc_starts,
        rpc_start,
    })
}

/// The `Start` entries of `fork`, and of the `report_and_bump` RPC to `b` under `request_key`,
/// each with its parent `Start`.
#[allow(clippy::type_complexity)]
fn fork_and_report_rpc_starts(
    entries: &[PublicOplogEntryWithIndex],
    b: &OwnedAgentId,
    request_key: &InvocationRequestKey,
) -> (
    Vec<(OplogIndex, Option<OplogIndex>)>,
    Vec<(OplogIndex, Option<OplogIndex>)>,
) {
    let mut fork = Vec::new();
    let mut rpc = Vec::new();
    for entry in entries {
        if let PublicOplogEntry::Start(start) = &entry.entry {
            if start.function_name == GolemApiFork::FQFN {
                fork.push((entry.oplog_index, start.parent_start_index));
            }
            if start.function_name == GolemRpcWasmRpcInvokeAndAwaitResult::FQFN
                && let Some(request) = &start.request
                && let Ok(request) = HostRequestGolemRpcInvoke::from_value(request.value())
                && request.method_name == "report_and_bump"
            {
                assert_eq!(request.remote_agent_id, b.agent_id, "recorded RPC target");
                assert_eq!(&request.request_key, request_key, "recorded RPC key");
                rpc.push((entry.oplog_index, start.parent_start_index));
            }
        }
    }
    (fork, rpc)
}

/// Asserts that the RPC at `rpc_start` has neither an `End` nor a `Cancelled`.
fn assert_rpc_incomplete(entries: &[PublicOplogEntryWithIndex], rpc_start: OplogIndex) {
    assert_eq!(
        entries.call(rpc_start).terminal_count(),
        0,
        "the held RPC must not have a terminal"
    );
}

/// After the restart, the call completes with the callers that it had before, the lost RPC was
/// sent again with its key and caller, the records did not change, and B applied its bump once.
async fn the_recovered_call_keeps_every_caller(
    harness: &ChainHarness,
    key: &IdempotencyKey,
    user: &Caller,
    mode: &'static str,
    dispatches: &Mutex<Vec<Dispatch>>,
    lost: LostAnswer,
) -> anyhow::Result<()> {
    let a = harness.agent("chain-a");
    let b = harness.report_agent("chain-b");
    let result: StreamEvidence = within(
        RECOVERED_CALL_TIMEOUT,
        "the recovered call",
        invoke_chain(
            harness.executor.clone(),
            harness.caller_component.clone(),
            key.clone(),
            user.clone(),
            mode,
        ),
    )
    .await??
    .into_typed()?;
    assert_eq!(result.completion, "ok", "{result:?}");
    let output = String::from_utf8(result.output)?;
    let (tool_view, agent_view) = output.split_once('\n').expect("two lines");
    assert_eq!(tool_view, callers::caller_text(&lost.tool_caller));
    assert_eq!(agent_view, callers::caller_text(&lost.agent_caller));

    let caller_oplog = harness.executor.get_oplog(&a, OplogIndex::INITIAL).await?;
    OplogShape::of(&caller_oplog).assert_settled();
    assert_eq!(
        fork_and_report_rpc_starts(&caller_oplog, &b, &lost.request_key),
        (lost.fork_starts, lost.rpc_starts)
    );
    assert_eq!(
        caller_oplog.call(lost.rpc_start).ends.len(),
        1,
        "recovery must finish the original RPC Start"
    );

    // The lost call was sent again with its key and the caller it had.
    let dispatches = dispatches.lock().unwrap().clone();
    assert_eq!(dispatches.len(), 2, "{dispatches:?}");
    assert_eq!(dispatches[1].0.as_ref(), Some(&lost.live_key));
    for (_, callee_caller) in &dispatches {
        assert_eq!(
            callers::caller_text(callee_caller),
            callers::caller_text(&lost.agent_caller)
        );
    }

    // The records did not change.
    let tool_starts_after =
        tool_start_callers(harness.executor.recorded_callers(&a.agent_id).await);
    assert_eq!(tool_starts_after, lost.tool_starts_before);
    let b_after = harness.executor.recorded_callers(&b.agent_id).await;
    assert_eq!(b_after, lost.b_before);
    for (name, recorded) in &b_after {
        assert_eq!(*recorded, lost.agent_caller, "{name}");
    }

    // B started one invocation under the original key and applied the bump once.
    let target_invocation_id = lost.target_invocation_id;
    let target_oplog = harness.executor.get_oplog(&b, OplogIndex::INITIAL).await?;
    assert_eq!(target_oplog.count_of(|entry| matches!(entry,
        PublicOplogEntry::AgentInvocationFinished(finished) if finished.invocation_id == target_invocation_id
    )), 1, "recovery must retain one callee result under the original key");
    let bump_starts: Vec<_> = target_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "report_and_bump" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(bump_starts, vec![target_invocation_id]);
    let target = agent_key!("CallerReport", "chain-b");
    assert_eq!(harness.report_count("chain-b").await?, 1);
    harness
        .executor
        .invoke_and_await_agent(&harness.provider_component, &target, "bump", data_value!())
        .await?;
    assert_eq!(
        harness.report_count("chain-b").await?,
        2,
        "a fresh invocation must continue from one effect"
    );
    Ok(())
}

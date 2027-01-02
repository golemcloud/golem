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

//! Standalone tool owners and the guest invocation ID of a tool.

use super::standalone_fixture::BaselineOwnerComponentService;
use super::support::result_contracts;
use super::*;
use crate::rpc::guest_invocation_handles::HandleAnswer;
use golem_common::model::agent::AgentFileContentHash;
use golem_common::model::card::EffectiveSurface;
use golem_common::model::component::{AgentFilePath, AgentFilePermissions, InitialAgentFile};
use golem_common::model::environment::EnvironmentIdentity;
use golem_common::model::tool::ToolActivationSnapshot;
use golem_test_framework::dsl::invocation_session::SessionTerminal;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use golem_worker_executor_test_utils::scheduler_storage_decorator::SchedulerStorageDecorator;
use golem_worker_executor_test_utils::{RpcDecorator, Teardown, WakeRecording};
use test_r::{inherit_test_dep, test, timeout};

#[path = "terminal_owner_recovery.rs"]
mod terminal_owner_recovery;

inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_pending_standalone_tool_wakes_its_suspended_handle_waiter(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] probe: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let wakes = Arc::new(WakeRecording::default());
    let mut overrides = fixture.overrides.clone();
    overrides.configure = Some(Arc::new(|config| {
        config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
        config.suspend.rpc_suspend_after = Duration::from_secs(2);
        config.suspend.rpc_poll_after = Duration::from_secs(300);
        config.suspend.rpc_wake_fallback_after = Duration::from_secs(300);
    }));
    overrides.wrap_rpc = Some(wakes.clone().wrap_rpc());
    let executor = executor.restart_with(Teardown::Drop, overrides).await?;
    let probe_component = executor
        .component_dep(&fixture.context.default_environment_id, probe)
        .store()
        .await?;
    let probe_key = agent_key!("HandleProbe", "standalone-tool-waiter");
    let waiter = executor
        .start_agent(&probe_component.id, probe_key.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&waiter).await?.fingerprint;
    let mut call = fixture
        .call(&executor, &IdempotencyKey::fresh().value, "native-order")
        .await?;
    call.request.caller = Some(
        golem_worker_executor_test_utils::callers::agent_in(
            waiter.agent_id,
            AgentTypeName("HandleProbe".into()),
            fingerprint,
            waiter.environment_id,
        )
        .into(),
    );
    fixture.environment.set_tool_type_id(
        fixture.context.default_environment_id,
        ToolName::try_from("streaming").unwrap(),
        fixture.tools.deployment.registered_tools[&ToolName::try_from("streaming").unwrap()]
            .type_id,
    );
    fixture.effect_gate.hold_next.store(true, Ordering::SeqCst);
    let session = call.attach(&executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the pending tool's held effect",
        fixture.effect_gate.arrived.notified(),
    )
    .await?;
    let id = call.invocation_id.to_string();
    let waiting = tokio::spawn({
        let executor = executor.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &probe_component,
                    &probe_key,
                    "await_tool",
                    data_value!("streaming", id),
                )
                .await
        }
    });
    executor
        .wait_for_status(&waiter, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    let oplog = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(oplog.count_of(|entry| matches!(entry, PublicOplogEntry::RpcWaiterRegistered(params) if params.waiter_agent_id == waiter.agent_id)), 1);

    fixture.effect_gate.release.notify_one();
    let answer = within(
        Duration::from_secs(15),
        "the tool completion to wake the agent",
        waiting,
    )
    .await???
    .into_typed::<HandleAnswer>()?;
    assert_eq!(answer, HandleAnswer::Unit);
    session.result().await?;
    assert_eq!(wakes.sent.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    spin_until(SETTLE_TIMEOUT, "the persisted tool waiter wake", || async {
        let oplog = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        Ok(
            if oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::RpcWaitersWoken(_)))
            {
                Ok(())
            } else {
                Err("no committed wake".into())
            },
        )
    })
    .await?;
    Ok(())
}

/// For each successful tool await, how many contracts it named and whether it got one.
#[derive(Default)]
struct ContractTransfers(std::sync::Mutex<Vec<(usize, bool)>>);

#[async_trait::async_trait]
impl RpcDecorator for ContractTransfers {
    async fn invocation_handle(
        &self,
        inner: &dyn golem_worker_executor::services::rpc::Rpc,
        invocation_id: &OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &golem_service_base::model::auth::AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        use golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_success;
        let answer = inner
            .invocation_handle(
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contracts,
            )
            .await?;
        if let Some(invocation_handle_success::Result::ToolSuccess(success)) = &answer.result {
            let value = success.value.as_ref().expect("a tool value");
            self.0
                .lock()
                .unwrap()
                .push((known_contracts.len(), value.contract.is_some()));
        }
        Ok(answer)
    }
}

impl ContractTransfers {
    fn take(&self) -> Vec<(usize, bool)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn an_agent_gets_the_contract_of_a_repeated_tool_result_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] probe: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let transfers = Arc::new(ContractTransfers::default());
    let mut overrides = fixture.overrides.clone();
    overrides.wrap_rpc = Some(transfers.clone().wrap_rpc());
    let executor = executor.restart_with(Teardown::Drop, overrides).await?;
    let probe_component = executor
        .component_dep(&fixture.context.default_environment_id, probe)
        .store()
        .await?;
    let probe_key = agent_key!("HandleProbe", "repeated-tool-awaits");
    let waiter = executor
        .start_agent(&probe_component.id, probe_key.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&waiter).await?.fingerprint;
    let mut call = fixture
        .call(&executor, &IdempotencyKey::fresh().value, "native-order")
        .await?;
    call.request.caller = Some(
        golem_worker_executor_test_utils::callers::agent_in(
            waiter.agent_id,
            AgentTypeName("HandleProbe".into()),
            fingerprint,
            waiter.environment_id,
        )
        .into(),
    );
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        fixture.tools.deployment.registered_tools[&tool].type_id,
    );
    call.attach(&executor).await?.result().await?;
    let id = call.invocation_id.to_string();
    let await_tool = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        let answer = executor
            .invoke_and_await_agent(
                &probe_component,
                &probe_key,
                "await_tool",
                data_value!("streaming", id.clone()),
            )
            .await?
            .into_typed::<HandleAnswer>()?;
        assert_eq!(answer, HandleAnswer::Unit);
        Ok(())
    };

    await_tool(&executor).await?;
    await_tool(&executor).await?;
    assert_eq!(transfers.take(), [(0, true), (1, false)]);
    let executor = executor.restart(Teardown::Drop).await?;
    await_tool(&executor).await?;
    assert_eq!(
        transfers.take(),
        [(1, false)],
        "completed awaits replay locally, and the oplog still has their contract"
    );

    let contracts = result_contracts(&executor, &waiter.agent_id).await?;
    let entries: Vec<_> = contracts.schemas.keys().copied().collect();
    let [contract] = entries[..] else {
        anyhow::bail!("expected one contract entry: {entries:?}");
    };
    assert_eq!(contracts.named_by_ends, [contract; 3]);
    let oplog = executor.get_oplog(&waiter, OplogIndex::INITIAL).await?;
    let shown: Vec<_> = oplog
        .starts_of("golem::rpc::invocation::await")
        .iter()
        .map(|start| match &oplog.call(start.oplog_index).ends[..] {
            [end] => match &end.entry {
                PublicOplogEntry::End(end) => end.response.clone().expect("a recorded response"),
                other => panic!("expected an End: {other:?}"),
            },
            ends => panic!("expected one End: {ends:?}"),
        })
        .collect();
    assert_eq!(shown.len(), 3);
    assert!(
        shown.iter().all(|response| response == &shown[0]),
        "the public oplog shows the result of a repeated await like the first one: {shown:?}"
    );
    Ok(())
}

/// One await answers with the value and its contract. Only an await that names the digest of that
/// contract among those it knows gets the value alone.
async fn assert_contract_sent_unless_known(
    rpc: &dyn golem_worker_executor::services::rpc::Rpc,
    handle: &OwnedInvocationId,
    observer: &Caller,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        HandleToolValue, InvocationHandleOperation, invocation_handle_success,
    };
    use golem_common::model::oplog::ToolResultContract;

    let awaited = async |known_contracts: &[[u8; 32]]| -> anyhow::Result<HandleToolValue> {
        let answer = rpc
            .invocation_handle(
                handle,
                observer,
                &Default::default(),
                InvocationHandleOperation::Await,
                &golem_service_base::model::auth::AuthCtx::System,
                known_contracts,
            )
            .await?;
        match answer.result {
            Some(invocation_handle_success::Result::ToolSuccess(success)) => success
                .value
                .ok_or_else(|| anyhow::anyhow!("no tool value")),
            other => anyhow::bail!("expected a tool success: {other:?}"),
        }
    };
    let first = awaited(&[]).await?;
    let contract = first.contract.clone().expect("an unknown contract is sent");
    let digest = ToolResultContract::digest_of(&contract);
    assert_eq!(first.contract_digest, digest);
    assert_eq!(awaited(&[[0; 32]]).await?, first);
    assert_eq!(
        awaited(&[[0; 32], digest]).await?,
        HandleToolValue {
            contract: None,
            ..first
        }
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn tool_guest_invocation_id_names_its_public_owner_and_can_call_an_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation as Operation;
    use golem_service_base::model::auth::AuthCtx;
    use golem_worker_executor::services::rpc::Rpc;
    use golem_worker_executor::services::{HasShardService, UsesAllDeps};
    use golem_worker_executor_test_utils::{EmulatedWorkerService, WorkerServiceOptions, callers};
    let management = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let captured = Arc::new(std::sync::Mutex::new(None::<Arc<dyn Rpc>>));
    let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::for_context(&context));
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        create_direct_invocation_auth: Some(Arc::new({
            let management = management.clone();
            move || {
                Arc::new(crate::invocation_reads::HandleManagementAuth::new(
                    management.clone(),
                ))
            }
        })),
        wrap_rpc: Some(Arc::new({
            let captured = captured.clone();
            move |rpc| {
                *captured.lock().unwrap() = Some(rpc.clone());
                rpc
            }
        })),
        wrap_component_service: Some(Arc::new(|inner| {
            Arc::new(BaselineOwnerComponentService {
                inner,
                owner_loads: Default::default(),
                http_port: 0,
                extra_env: Default::default(),
                plugins: Default::default(),
            })
        })),
        ..Default::default()
    }
    .with_worker_service(&worker_service);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let BaselineToolDeployment {
        component,
        deployment,
        ..
    } = BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let type_id = deployment.registered_tools[&tool].type_id;
    environment_state.set_tool_type_id(context.default_environment_id, tool.clone(), type_id);
    // This scenario compares standalone and hosted identities on the same component.
    let agent_owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName("ToolStreamingCaller".into()),
    };
    assert!(deployment.tool_bindings.contains_key(&agent_owner));
    environment_state.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(deployment),
    );
    let hosted = executor
        .start_agent(&component.id, agent_key!("ToolStreamingCaller", "guest-id"))
        .await?;
    let fingerprint = executor.get_worker_metadata(&hosted).await?.fingerprint;
    let observer = callers::agent_in(
        hosted.agent_id,
        AgentTypeName("ToolStreamingCaller".into()),
        fingerprint,
        hosted.environment_id,
    );
    let local = captured.lock().unwrap().take().unwrap();
    let remote = worker_service.remote_rpc(
        executor
            .active_agent(&hosted)
            .await
            .unwrap()
            .primary()
            .all()
            .shard_service(),
        environment_state.clone(),
    );
    let AuthCtx::User(user) = executor.auth_ctx() else {
        anyhow::bail!("expected user auth")
    };
    let unprivileged_auth = AuthCtx::agent_with_effective_surface(
        user.account_id,
        user.account_email,
        EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: Vec::new(),
            upper: Vec::new(),
        },
    );
    for standalone in [true, false] {
        let key = IdempotencyKey::fresh();
        let request_key = InvocationRequestKey::external(executor.idempotency_scope(), Some(&key));
        let call = executor
            .standalone_tool(
                &component,
                type_id,
                "streaming",
                "invocation-id",
                &key,
                InvocationIdInput {
                    rpc_name: standalone.then(|| "standalone-guest-id".into()),
                }
                .into_typed_schema_value()?,
            )
            .await?;
        let owner = if standalone {
            call.owned.agent_id
        } else {
            hosted.agent_id
        };
        let expected = if standalone {
            OwnedInvocationId::new(InvocationOwner::Tool(tool.clone()), call.invocation_id)
        } else {
            request_key.finalize(owner, fingerprint, "tool:streaming/invocation-id")
        };
        let result = if standalone {
            call.attach(&executor).await?.result().await?
        } else {
            let mut request = call.request;
            request.target = Some(id_target(&hosted));
            request.idempotency_key = Some(key.into());
            request.expected_callee_fingerprint = Some(fingerprint.0.into());
            request.external_tool.as_mut().unwrap().fresh_owner = false;
            executor.invoke_agent_session(request).await?
        };
        for rpc in [local.as_ref(), &remote as &dyn Rpc] {
            let handles = [
                expected.clone(),
                OwnedInvocationId::new(owner, expected.id()),
            ];
            for handle in &handles {
                let observed = rpc
                    .invocation_handle(
                        handle,
                        &observer,
                        &Default::default(),
                        Operation::Await,
                        &AuthCtx::System,
                        &[],
                    )
                    .await?;
                let output = crate::invocation_reads::awaited_result(observed.result)?;
                assert_eq!(output.result, result.result);
            }
            assert_contract_sent_unless_known(rpc, &expected, &observer).await?;
            management.store(false, Ordering::SeqCst);
            let denied = rpc
                .invocation_handle(
                    &expected,
                    &observer,
                    &Default::default(),
                    Operation::Status,
                    &unprivileged_auth,
                    &[],
                )
                .await
                .unwrap_err();
            assert!(
                matches!(denied, WorkerExecutorError::PermissionDenied { .. }),
                "{denied:?}"
            );
            if standalone {
                let absent = OwnedInvocationId::new(
                    InvocationOwner::Tool("unregistered-tool".try_into().unwrap()),
                    expected.id(),
                );
                let absent_denied = rpc
                    .invocation_handle(
                        &absent,
                        &observer,
                        &Default::default(),
                        Operation::Status,
                        &unprivileged_auth,
                        &[],
                    )
                    .await
                    .unwrap_err();
                assert_eq!(absent_denied.to_string(), denied.to_string());
            }
            management.store(true, Ordering::SeqCst);
        }
        let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
            anyhow::bail!("expected a tool result");
        };
        let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
        let PublicExternalToolResult::Success(result) = result else {
            anyhow::bail!("tool failed: {result:?}");
        };
        assert_eq!(
            result.result.unwrap().value(),
            &SchemaValue::String(expected.to_string())
        );
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_owner_converges_and_recovers_without_repeating_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let component = &fixture.tools.component;
    let provider_component = &fixture.tools.provider;
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    let call = fixture
        .call(&executor, &IdempotencyKey::fresh().value, "native-order")
        .await?;
    let owned = call.owned.clone();
    let request = call.request.clone();

    // Concurrent same-key callers, reverse result observation → one Started and one effect.
    effect_gate.hold_next.store(true, Ordering::SeqCst);
    let (first_session, second_session) =
        tokio::join!(call.attach(&executor), call.attach(&executor));
    let sessions = [first_session?, second_session?];
    within(
        SETTLE_TIMEOUT,
        "the held effect to reach its gate",
        effect_gate.arrived.notified(),
    )
    .await?;
    effect_gate.release.notify_one();
    let mut results = Vec::new();
    // Observe responses in reverse caller order while both sessions remain attached.
    for session in sessions.into_iter().rev() {
        results.push(session.result().await?);
    }
    let second = results.remove(0);
    let first = results.remove(0);
    assert_eq!(first, second);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.owner_loads(), 0);
    let metadata = executor.get_worker_metadata(&owned).await?;
    assert_eq!(metadata.owner_kind, OwnerKind::StandaloneTool);
    let before = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
    assert!(
        matches!(&before[0].entry, PublicOplogEntry::Create(parameters) if parameters.agent_mode == AgentMode::Durable)
    );
    // The removed component selector is invalid even for a completed same-key invocation.
    let mut conflict = request.clone();
    conflict.component_id = Some(provider_component.id.into());
    let error = executor.invoke_agent_session(conflict).await.unwrap_err();
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::InvalidRequest { .. }),
                ..
            })
        ),
        "obsolete standalone component selectors must be rejected: {error:#}"
    );
    assert_eq!(
        before,
        executor.get_oplog(&owned, OplogIndex::INITIAL).await?
    );
    let mut conflict = request.clone();
    let changed_input = ToolValueInput {
        value: "native-error".into(),
    }
    .into_typed_schema_value()?;
    conflict.external_tool.as_mut().unwrap().input =
        Some(changed_input.try_into().map_err(anyhow::Error::msg)?);
    let error = executor.invoke_agent_session(conflict).await.unwrap_err();
    assert_eq!(
        error
            .invocation_error()
            .expect("typed rejection")
            .rejection_reason(),
        Some(InvocationRejectionReason::IdempotencyConflict)
    );
    for error in [
        executor
            .fork_worker(&owned, REJECTED_OPERATION_CUT)
            .await
            .unwrap_err(),
        executor
            .auto_update_worker(&owned, component.revision, false)
            .await
            .unwrap_err(),
        executor
            .manual_update_worker(&owned, component.revision, false)
            .await
            .unwrap_err(),
        executor
            .snapshot_assisted_update_worker(&owned, component.revision, false)
            .await
            .unwrap_err(),
        executor
            .revert(
                &owned,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: REJECTED_OPERATION_CUT,
                }),
            )
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(
                error.downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::NotAnAgent { .. })
            ),
            "{error:#}"
        );
    }
    // The transport uses the owner's internal agent-shaped address. Its handle still observes
    // the standalone tool and cancelling a completed invocation withdraws nothing.
    let handle_caller = callers::tool_principal(owned.environment_id, "streaming");
    for operation in [
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Status,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Await,
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Cancel,
    ] {
        let result = executor
            .client
            .clone()
            .invocation_handle(
                golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest {
                    ancestors: Default::default(),
                    agent_id: Some(owned.agent_id.into()),
                    environment_id: Some(owned.environment_id.into()),
                    invocation_id: Some(call.invocation_id.0.into()),
                    caller: Some(Caller::entry(handle_caller.clone()).into()),
                    auth_ctx: Some(golem_service_base::model::auth::AuthCtx::System.into()),
                    operation: operation as i32,
                    known_contract_digests: Vec::new(),
                },
            )
            .await?
            .into_inner()
            .result;
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationHandleOperation as Operation, invocation_handle_response,
            invocation_handle_success,
        };
        let Some(invocation_handle_response::Result::Success(answer)) = result else {
            anyhow::bail!("{operation:?}: {result:?}");
        };
        match (operation, answer.result) {
            (Operation::Status, Some(invocation_handle_success::Result::Status(status))) => {
                assert_eq!(status, InvocationLifecycleState::Completed as i32);
            }
            (Operation::Await, answer) => {
                assert_eq!(
                    crate::invocation_reads::awaited_result(answer)?.result,
                    first.result
                );
            }
            (Operation::Cancel, Some(invocation_handle_success::Result::Cancelled(withdrawn))) => {
                assert!(!withdrawn);
            }
            (_, answer) => anyhow::bail!("{operation:?}: {answer:?}"),
        }
    }
    assert_eq!(
        before,
        executor.get_oplog(&owned, OplogIndex::INITIAL).await?
    );
    let executor = executor.restart(Teardown::Drop).await?;
    verify_completed_standalone_after_restart(&executor, &fixture, &call, first).await
}

async fn verify_completed_standalone_after_restart(
    executor: &TestWorkerExecutor,
    fixture: &StandaloneFixture,
    call: &StandaloneToolCall,
    first: InvocationSessionResult,
) -> anyhow::Result<()> {
    let owned = &call.owned;
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    // Completed replay after executor restart → same result, one Started/Finished and no new effect.
    assert_eq!(first, call.result(executor).await?);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(effect_gate.attempts.load(Ordering::SeqCst), 1);
    let oplog = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_))),
        1
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        1
    );
    assert!(oplog.snapshot_indexes().is_empty());
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_scheduled_and_cancelled_invocations_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let effects = &fixture.effects;
    let scheduled_request = async |label: &str| -> anyhow::Result<StandaloneToolCall> {
        let mut call = fixture.call(&executor, label, "native-order").await?;
        call.request.mode = ProtoInvocationMode::Schedule as i32;
        let due = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1);
        call.request.schedule_at = Some(prost_types::Timestamp {
            seconds: due.as_second(),
            nanos: due.subsec_nanosecond(),
        });
        Ok(call)
    };
    let StandaloneToolCall {
        owned: scheduled_owner,
        request: mut scheduled,
        ..
    } = scheduled_request("scheduled-survives-restart").await?;
    let due_after_restart = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10);
    scheduled.schedule_at = Some(prost_types::Timestamp {
        seconds: due_after_restart.as_second(),
        nanos: due_after_restart.subsec_nanosecond(),
    });
    let StandaloneToolCall {
        owned: pending_owner,
        invocation_id: pending_id,
        request: pending,
    } = scheduled_request("cancelled-due-pending").await?;
    let StandaloneToolCall {
        owned: cancelled_owner,
        invocation_id: cancelled_id,
        request: mut cancelled,
    } = scheduled_request("cancelled-across-restart").await?;
    let future = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
    cancelled.schedule_at = Some(prost_types::Timestamp {
        seconds: future.as_second(),
        nanos: 0,
    });
    executor.invoke_agent_session(scheduled.clone()).await?;
    executor.invoke_agent_session(pending.clone()).await?;
    executor.invoke_agent_session(cancelled.clone()).await?;
    for owner in [&scheduled_owner, &pending_owner, &cancelled_owner] {
        let oplog = executor.get_oplog(owner, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog.count_of(|entry| matches!(entry, PublicOplogEntry::PendingAgentInvocation(_))),
            1
        );
        assert!(oplog.invocation_starts().is_empty());
    }
    // Schedule pending entry; restart before due → no execution before the deadline.
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        None,
    );
    let executor = executor.restart(Teardown::Drop).await?;
    verify_scheduled_and_cancelled_after_restart(
        &executor,
        &fixture,
        ScheduledInvocations {
            scheduled,
            pending_owner,
            pending_id,
            pending,
            cancelled_owner,
            cancelled_id,
            cancelled,
            due_after_restart,
        },
    )
    .await
}

struct ScheduledInvocations {
    scheduled: InvocationStart,
    pending_owner: OwnedAgentId,
    pending_id: InvocationId,
    pending: InvocationStart,
    cancelled_owner: OwnedAgentId,
    cancelled_id: InvocationId,
    cancelled: InvocationStart,
    due_after_restart: jiff::Timestamp,
}

async fn refuse_changed_activation(
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
) -> anyhow::Result<()> {
    let outcome = executor
        .open_unvalidated_session(call.request.clone())
        .await?
        .collect()
        .await?;
    assert!(
        matches!(
            outcome.terminal,
            SessionTerminal::Rejected(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::InvalidRequest { ref details }), ..
            }) if details == "standalone tool activation changed after admission; retry through the worker service"
        ),
        "unexpected activation refusal: {:?}",
        outcome.terminal
    );
    Ok(())
}

#[test]
#[timeout("3m")]
async fn standalone_admitted_activation_that_differs_from_its_revision_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let mut call = fixture
        .call(&executor, "changed-definition", "native-order")
        .await?;
    // The executor resolves the activation again at the admitted deployment revision and
    // refuses a start whose admitted activation it cannot reproduce exactly.
    let external_tool = call.request.external_tool.as_mut().unwrap();
    let (consumer, mut admitted): (EnvironmentIdentity, ToolActivationSnapshot) =
        golem_common::serialization::deserialize(
            external_tool.admitted_activation.as_deref().unwrap(),
        )
        .map_err(anyhow::Error::msg)?;
    admitted
        .registered_tool
        .definition
        .version
        .push_str("-changed");
    external_tool.admitted_activation = Some(
        golem_common::serialization::serialize(&(consumer, admitted))
            .map_err(anyhow::Error::msg)?,
    );

    refuse_changed_activation(&executor, &call).await?;

    assert!(
        executor
            .get_worker_metadata_opt(&call.owned)
            .await?
            .is_none()
    );
    assert!(executor.stored_oplog(&call.owned.agent_id).await.is_empty());
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.owner_loads(), 0);
    Ok(())
}

#[test]
#[timeout("3m")]
async fn standalone_stored_owner_refuses_another_admitted_pin_and_retries_without_discovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let admitted_a = fixture
        .call(&executor, "competing-pin", "native-order")
        .await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let mut changed = fixture.tools.deployment.clone();
    changed
        .registered_tools
        .get_mut(&tool)
        .unwrap()
        .registration
        .definition
        .version
        .push_str("-changed");
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(changed),
    );
    let admitted_b = fixture
        .call(&executor, "competing-pin", "native-order")
        .await?;
    assert_eq!(admitted_a.owned, admitted_b.owned);
    assert_ne!(
        admitted_a
            .request
            .external_tool
            .as_ref()
            .unwrap()
            .admitted_activation,
        admitted_b
            .request
            .external_tool
            .as_ref()
            .unwrap()
            .admitted_activation,
    );
    let result = admitted_b.result(&executor).await?;
    let before = executor.stored_oplog(&admitted_b.owned.agent_id).await;

    refuse_changed_activation(&executor, &admitted_a).await?;

    assert_eq!(
        executor.stored_oplog(&admitted_b.owned.agent_id).await,
        before
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        None,
    );
    let retained = fixture
        .call(&executor, "competing-pin", "native-order")
        .await?;
    assert_eq!(
        retained
            .request
            .external_tool
            .as_ref()
            .unwrap()
            .admitted_activation,
        admitted_b
            .request
            .external_tool
            .as_ref()
            .unwrap()
            .admitted_activation,
        "retained requests reuse the stored pin, not current discovery"
    );
    assert_eq!(retained.result(&executor).await?, result);
    assert_eq!(admitted_b.result(&executor).await?, result);
    // A lookup only reads, so it needs no admission pin.
    let mut lookup = admitted_b.request.clone();
    lookup.mode = ProtoInvocationMode::Lookup as i32;
    lookup.attempt_id = Some(uuid::Uuid::new_v4().into());
    lookup.external_tool.as_mut().unwrap().admitted_activation = None;
    let looked_up = executor.invoke_agent_session(lookup).await?;
    assert_eq!(
        looked_up.result, result.result,
        "a pinless lookup returns the recorded result"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    OplogShape::of(
        &executor
            .get_oplog(&admitted_b.owned, OplogIndex::INITIAL)
            .await?,
    )
    .assert_settled();
    Ok(())
}

async fn verify_scheduled_and_cancelled_after_restart(
    executor: &TestWorkerExecutor,
    fixture: &StandaloneFixture,
    calls: ScheduledInvocations,
) -> anyhow::Result<()> {
    let ScheduledInvocations {
        scheduled,
        pending_owner,
        pending_id,
        pending,
        cancelled_owner,
        cancelled_id,
        cancelled,
        due_after_restart,
    } = calls;
    let effects = &fixture.effects;
    assert!(
        jiff::Timestamp::now() < due_after_restart,
        "restart must precede the scheduled deadline"
    );
    // Only the starter of a standalone invocation may cancel it.
    let starter = executor.as_requester(golem_worker_executor_test_utils::callers::account(
        fixture.context.account_id,
    ));
    assert!(
        starter
            .cancel_invocation(&pending_owner, &pending_id)
            .await?
    );
    assert!(
        starter
            .cancel_invocation(&cancelled_owner, &cancelled_id)
            .await?
    );
    fixture.release_wakes.cancel();
    let mut await_scheduled = scheduled;
    await_scheduled.mode = ProtoInvocationMode::Await as i32;
    await_scheduled.schedule_at = None;
    executor.invoke_agent_session(await_scheduled).await?;
    assert!(
        jiff::Timestamp::now() >= due_after_restart,
        "the scheduled invocation completed before its deadline"
    );
    executor.invoke_agent_session(pending).await?;
    executor.invoke_agent_session(cancelled).await?;
    // Pending and scheduled cancellation → cancelled status and zero additional effect.
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    for (owner, id) in [
        (&pending_owner, pending_id),
        (&cancelled_owner, cancelled_id),
    ] {
        let summary = executor
            .get_invocation(&owner.agent_id, owner.environment_id, id)
            .await?
            .expect("invocation lookup")
            .expect("cancelled invocation remains readable");
        assert_eq!(summary.state, InvocationLifecycleState::Cancelled as i32);
    }
    let pending_oplog = executor
        .get_oplog(&pending_owner, OplogIndex::INITIAL)
        .await?;
    assert!(pending_oplog.invocation_starts().is_empty());
    assert_eq!(
        pending_oplog
            .count_of(|entry| matches!(entry, PublicOplogEntry::CancelPendingInvocation(_))),
        1
    );
    let cancelled_oplog = executor
        .get_oplog(&cancelled_owner, OplogIndex::INITIAL)
        .await?;
    assert!(cancelled_oplog.invocation_starts().is_empty());
    assert_eq!(
        cancelled_oplog
            .count_of(|entry| matches!(entry, PublicOplogEntry::CancelPendingInvocation(_))),
        1
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_invalid_activation_does_not_create_an_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let mut obsolete = fixture
        .call(&executor, "obsolete-selector", "native-order")
        .await?;
    obsolete.request.component_id = Some(fixture.tools.component.id.into());
    let error = executor
        .invoke_agent_session(obsolete.request)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::InvalidRequest { .. }),
                ..
            })
        ),
        "obsolete standalone component selectors must be rejected: {error:#}"
    );
    assert!(executor.get_worker_metadata(&obsolete.owned).await.is_err());
    assert!(
        executor
            .stored_oplog(&obsolete.owned.agent_id)
            .await
            .is_empty()
    );
    // Both deployment and canonical-command validation precede the durable Create pin.
    let StandaloneToolCall {
        owned: unaccepted_owner,
        request: mut unaccepted,
        ..
    } = fixture
        .call(&executor, "standalone-unaccepted", "standalone-unaccepted")
        .await?;
    unaccepted
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(999);
    let error = executor
        .invoke_agent_session(unaccepted.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::DeploymentRevisionMismatch { .. }),
                ..
            })
        ),
        "{error:#}"
    );
    assert!(
        executor
            .get_worker_metadata(&unaccepted_owner)
            .await
            .is_err()
    );
    assert!(
        executor
            .stored_oplog(&unaccepted_owner.agent_id)
            .await
            .is_empty()
    );
    unaccepted
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = None;
    unaccepted.external_tool.as_mut().unwrap().command_path = vec!["not-a-command".into()];
    let error = executor.invoke_agent_session(unaccepted).await.unwrap_err();
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected { worker_error: Some(WorkerExecutorError::InvalidRequest { details }), .. })
                if details.contains("canonical names")
        ),
        "{error:#}"
    );
    assert!(
        executor
            .get_worker_metadata(&unaccepted_owner)
            .await
            .is_err()
    );
    assert!(
        executor
            .stored_oplog(&unaccepted_owner.agent_id)
            .await
            .is_empty()
    );

    // A start that refuses provisioned files is refused before the pin when the tool has files.
    let mut with_files = fixture.tools.deployment.clone();
    with_files
        .registered_tools
        .get_mut(&ToolName::try_from("streaming").unwrap())
        .unwrap()
        .registration
        .configuration
        .provision
        .files = vec![InitialAgentFile {
        content_hash: AgentFileContentHash(Default::default()),
        path: AgentFilePath::from_abs_str("/config/settings.txt").map_err(anyhow::Error::msg)?,
        permissions: AgentFilePermissions::ReadOnly,
        size: 1,
    }];
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(with_files),
    );
    let StandaloneToolCall {
        owned: files_owner,
        request: mut files,
        ..
    } = fixture
        .call(&executor, "standalone-files", "standalone-files")
        .await?;
    files
        .external_tool
        .as_mut()
        .unwrap()
        .refuse_provisioned_files = true;
    let error = executor.invoke_agent_session(files).await.unwrap_err();
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::ToolProvisionsFiles { tool_name }),
                ..
            }) if tool_name == "streaming"
        ),
        "{error:#}"
    );
    assert!(executor.get_worker_metadata(&files_owner).await.is_err());
    assert!(
        executor
            .stored_oplog(&files_owner.agent_id)
            .await
            .is_empty()
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_create_pin_survives_loss_before_pending_and_unavailable_discovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let discovery = Arc::new(ReorderedToolActivationService::default());
    let StandaloneSetup { fixture, executor } = StandaloneFixture::start_with_environment(
        last_unique_id,
        deps,
        provider,
        caller,
        Some(discovery.clone()),
    )
    .await?;
    discovery.use_context(&fixture.context).await;
    discovery.client_admissions.store(2, Ordering::SeqCst);
    *discovery.first_deployment.write().unwrap() = Some(Arc::new(fixture.tools.deployment.clone()));
    discovery.inner.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        Some(fixture.tools.deployment.clone()),
    );
    discovery.release_first_call();
    let call = fixture
        .call(&executor, "create-before-pending", "native-order")
        .await?;
    let fresh = fixture
        .call(&executor, "no-pin-during-discovery-outage", "native-order")
        .await?;
    let mut gate = executor
        .gate_before_next_oplog_commit(&call.owned.agent_id, |entry| {
            matches!(entry, OplogEntry::PendingAgentInvocation { .. })
        })
        .await;
    {
        let accepting = call.attach(&executor);
        tokio::pin!(accepting);
        tokio::select! {
            _ = gate.entered() => {}
            _ = &mut accepting => panic!("acceptance escaped the Pending commit gate"),
        }
    }
    let before = executor.stored_oplog(&call.owned.agent_id).await;
    assert_eq!(
        before.len(),
        1,
        "only Create may be durable before acceptance"
    );
    let OplogEntry::Create { parameters, .. } = &before[0] else {
        panic!("missing Create");
    };
    let pin = parameters
        .standalone_tool
        .as_ref()
        .expect("standalone pin")
        .activation
        .clone();
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    // Refuse the buffered Pending at storage, rather than letting shutdown drain it.
    take_agent_oplog_over_at_epoch(deps, &fixture.context, &call.owned, 1).await?;
    gate.release();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    assert_eq!(
        executor.stored_oplog(&call.owned.agent_id).await,
        before,
        "shutdown must not commit the unaccepted Pending entry"
    );
    drop(executor);
    discovery.unavailable.store(true, Ordering::SeqCst);
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let assigned = executor
        .client
        .clone()
        .assign_shards(AssignShardsRequest {
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(ProtoShardId { value: 0 }),
                epoch: 1,
            }],
            number_of_shards: 1,
            revision: 1,
            incarnation_id: "5eed0000-0000-4000-8000-000000000001".into(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    assert!(matches!(
        assigned.result,
        Some(assign_shards_response::Result::Success(_))
    ));
    let pinned_revision = pin.registered_tool.deployment_revision;
    let mismatched_revision = pinned_revision.next()?;
    let mut retry = call.request.clone();
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(mismatched_revision.into());
    let error = executor
        .invoke_agent_session(retry.clone())
        .await
        .expect_err("Create alone must not bypass expected deployment validation");
    assert!(
        matches!(
            error.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::DeploymentRevisionMismatch { .. }),
                ..
            })
        ),
        "{error:#}"
    );
    assert_eq!(
        executor.stored_oplog(&call.owned.agent_id).await,
        before,
        "a revision mismatch must leave only the winning Create"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    assert_eq!(discovery.activation_calls(), 3);
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(pinned_revision.into());
    let result = executor.invoke_agent_session(retry.clone()).await?;
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(mismatched_revision.into());
    assert_eq!(
        executor.invoke_agent_session(retry).await?,
        result,
        "an accepted retry must retain its result despite a changed expected revision"
    );
    assert_eq!(
        discovery.activation_calls(),
        3,
        "the Create pin bypasses unavailable discovery"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        executor
            .stored_oplog(&call.owned.agent_id)
            .await
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::PendingAgentInvocation { .. }))
            .count(),
        1,
        "accepted retries must not append another Pending"
    );
    assert_eq!(
        standalone_middleware::accepted_activation(&executor, &call.owned).await?,
        pin
    );
    assert!(fresh.result(&executor).await.is_err());
    assert!(
        executor
            .stored_oplog(&fresh.owned.agent_id)
            .await
            .is_empty()
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_accepted_revision_precedence_running_and_reconstructed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let call = fixture
        .call(&executor, "revision-precedence", "native-order")
        .await?;
    fixture.effect_gate.hold_next.store(true, Ordering::SeqCst);
    let original = call.attach(&executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the held effect to reach its gate",
        fixture.effect_gate.arrived.notified(),
    )
    .await?;
    let mut retry = call.request.clone();
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(999);
    let mut retried_call = fixture
        .call(&executor, "revision-precedence", "native-order")
        .await?;
    retried_call.request = retry.clone();
    let follower = retried_call.attach(&executor).await?;
    fixture.effect_gate.release.notify_one();
    let result = original.result().await?;
    assert_eq!(follower.result().await?, result);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);

    let executor = executor.restart(Teardown::Shutdown).await?;
    assert_eq!(executor.invoke_agent_session(retry.clone()).await?, result);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);

    let changed_input = ToolValueInput {
        value: "native-error".into(),
    }
    .into_typed_schema_value()?;
    retry.external_tool.as_mut().unwrap().input =
        Some(changed_input.try_into().map_err(anyhow::Error::msg)?);
    let error = executor.invoke_agent_session(retry).await.unwrap_err();
    assert_eq!(
        error
            .invocation_error()
            .expect("typed rejection")
            .rejection_reason(),
        Some(InvocationRejectionReason::IdempotencyConflict)
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        executor
            .stored_oplog(&call.owned.agent_id)
            .await
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::PendingAgentInvocation { .. }))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_checkpoint_crashes_do_not_repeat_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        mut executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let context = &fixture.context;
    let component = &fixture.tools.component;
    let deployment = &fixture.tools.deployment;
    let environment_state = &fixture.environment;
    let overrides = &fixture.overrides;
    let tool_name = ToolName::try_from("streaming").unwrap();
    let host_deployment = fixture.tools.replaced_by_host(&tool_name);
    for (value, before_crash, after_recovery) in [
        ("standalone-before-effect", 0, 1),
        ("standalone-after-effect", 2, 2),
    ] {
        let call = fixture.call(&executor, value, value).await?;
        let checkpoint = stop_at_effect_checkpoint(
            &mut fixture.checkpoints,
            &executor,
            &call,
            value,
            &fixture.effects,
            before_crash,
        )
        .await?;
        if value == "standalone-after-effect" {
            environment_state.set_tool_deployment(
                context.default_environment_id,
                component.id,
                component.revision,
                Some(host_deployment.clone()),
            );
        }
        let loads_before_recovery = fixture.owner_loads();
        drop(executor);
        drop(checkpoint);
        executor = start_with_overrides(deps, context, overrides.clone()).await?;
        replay_effect_checkpoint(&mut fixture.checkpoints, &executor, &call, value).await?;
        // Before/after recorded effect → recovery adds only the missing effect, never a duplicate.
        assert_eq!(fixture.effects.load(Ordering::SeqCst), after_recovery);
        assert_eq!(
            fixture.owner_loads(),
            loads_before_recovery,
            "standalone reconstruction must not load a consumer component"
        );
        assert_eq!(
            fixture.effect_gate.attempts.load(Ordering::SeqCst),
            after_recovery
        );
        environment_state.set_tool_deployment(
            context.default_environment_id,
            component.id,
            component.revision,
            Some(deployment.clone()),
        );
        let oplog = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_))),
            1
        );
        assert_eq!(
            oplog.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
            1
        );
        OplogShape::of(&oplog).assert_settled();
    }
    Ok(())
}

async fn stop_at_effect_checkpoint(
    checkpoints: &mut CrashCheckpointServer,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    value: &str,
    effects: &AtomicUsize,
    before_crash: usize,
) -> anyhow::Result<CrashCheckpoint> {
    call.start(executor).await?;
    let checkpoint = checkpoints.reach(value).await?;
    assert_eq!(
        effects.load(Ordering::SeqCst),
        before_crash,
        "effect count at {value}"
    );
    Ok(checkpoint)
}

async fn replay_effect_checkpoint(
    checkpoints: &mut CrashCheckpointServer,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    value: &str,
) -> anyhow::Result<()> {
    checkpoints.reach(value).await?.release().unwrap();
    call.result(executor).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_promise_completion_survives_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        mut executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let call = fixture
        .call(&executor, "standalone-promise", "standalone-promise")
        .await?;
    let promise = suspend_standalone_at_promise(&mut fixture, &executor, &call).await?;
    executor = executor.restart(Teardown::Drop).await?;
    complete_standalone_promise_after_restart(&fixture, &executor, &call, promise).await
}

async fn suspend_standalone_at_promise(
    fixture: &mut StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
) -> anyhow::Result<PromiseId> {
    call.start(executor).await?;
    let promise = fixture.promises.reach("standalone-promise").await?;
    wait_for_promise_checkpoint_to_await(executor, &call.owned.agent_id, &promise).await?;
    let fingerprint = executor.get_worker_metadata(&call.owned).await?.fingerprint;
    Ok(PromiseId {
        agent_id: call.owned.agent_id,
        fingerprint,
        oplog_idx: promise.oplog_index,
    })
}

async fn complete_standalone_promise_after_restart(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    promise: PromiseId,
) -> anyhow::Result<()> {
    executor
        .complete_promise(
            &fixture.context.default_environment_id,
            &promise,
            b"continue".to_vec(),
        )
        .await?;
    call.result(executor).await?;
    // Promise completion after reconstruction → one external effect.
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_ambiguous_http_retry_keeps_its_durable_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        fixture,
        mut executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let call = fixture
        .call(
            &executor,
            "standalone-held-effect",
            "standalone-held-effect",
        )
        .await?;
    let attempts = commit_effect_without_http_response(&fixture, &executor, &call).await?;
    drop(executor);
    fixture.effect_gate.release.notify_one();
    executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    verify_ambiguous_retry_after_restart(&fixture, &executor, &call, attempts).await
}

async fn commit_effect_without_http_response(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
) -> anyhow::Result<usize> {
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    effect_gate.hold_next.store(true, Ordering::SeqCst);
    call.start(executor).await?;
    within(
        SETTLE_TIMEOUT,
        "the held effect to reach its gate",
        effect_gate.arrived.notified(),
    )
    .await?;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let attempts_before_crash = effect_gate.attempts.load(Ordering::SeqCst);
    let before_response = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert!(
        before_response
            .starts_of("http::client::send")
            .iter()
            .any(|start| before_response.call(start.oplog_index).ends.is_empty()),
        "effect happened while its HTTP Start still had no End"
    );
    Ok(attempts_before_crash)
}

async fn verify_ambiguous_retry_after_restart(
    fixture: &StandaloneFixture,
    executor: &TestWorkerExecutor,
    call: &StandaloneToolCall,
    attempts_before_crash: usize,
) -> anyhow::Result<()> {
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    call.result(executor).await?;
    // Effect before End, executor loss → one retry attempt and no additional peer effect.
    assert_eq!(
        effect_gate.attempts.load(Ordering::SeqCst),
        attempts_before_crash + 1
    );
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "the external peer deduplicates the ambiguous retry by its durable HTTP key"
    );
    let recovered = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert_eq!(
        recovered.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_))),
        1
    );
    OplogRules::of(&recovered)
        .calls(Calls::all())
        .each_has(Terminals::at_least(1).after_start())
        .check();
    OplogShape::of(&recovered).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_retention_repairs_timers_and_fences_old_incarnations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    // Retention delivery runs until the replacement-incarnation phase explicitly pauses it.
    fixture.release_wakes.cancel();
    let owners = commit_terminal_before_retention_timer_insert(&mut fixture, &executor).await?;
    drop(executor);
    let executor = repair_retention_timers_after_restart(deps, &fixture, &owners).await?;
    drop(executor);
    verify_old_timer_cannot_delete_replacement(deps, &fixture, &owners).await
}

struct RetentionOwners {
    owned: OwnedAgentId,
    request: InvocationStart,
    fingerprint: AgentFingerprint,
    suspended_owner: OwnedAgentId,
    timer_crash_owner: OwnedAgentId,
    timer_crash_fingerprint: AgentFingerprint,
    timer_crash: InvocationStart,
}

async fn commit_terminal_before_retention_timer_insert(
    fixture: &mut StandaloneFixture,
    executor: &TestWorkerExecutor,
) -> anyhow::Result<RetentionOwners> {
    let original = fixture
        .call(executor, "standalone-retained", "native-order")
        .await?;
    original.result(executor).await?;
    let owned = original.owned;
    let request = original.request;
    let metadata = executor.get_worker_metadata(&owned).await?;
    let retention_insert = &fixture.retention_insert;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    let StandaloneToolCall {
        owned: suspended_owner,
        request: mut suspended,
        ..
    } = fixture
        .call(executor, "retention-suspended", "standalone-promise")
        .await?;
    suspended.mode = ProtoInvocationMode::Schedule as i32;
    executor.invoke_agent_session(suspended).await?;
    let suspended_promise = fixture.promises.reach("standalone-promise").await?;
    wait_for_promise_checkpoint_to_await(executor, &suspended_owner.agent_id, &suspended_promise)
        .await?;
    let StandaloneToolCall {
        owned: timer_crash_owner,
        request: timer_crash,
        ..
    } = fixture
        .call(
            executor,
            "standalone-retention-crash",
            "standalone-retention-crash",
        )
        .await?;
    retention_insert.hold_next.store(true, Ordering::SeqCst);
    let mut trigger = timer_crash.clone();
    trigger.mode = ProtoInvocationMode::Schedule as i32;
    executor.invoke_agent_session(trigger).await?;
    within(
        SETTLE_TIMEOUT,
        "the retention timer insert to reach its gate",
        retention_insert.arrived.notified(),
    )
    .await?;
    // Terminal persisted, timer insertion lost → cold load must repair deletion.
    let oplog = executor.stored_oplog(&timer_crash_owner.agent_id).await;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
    );
    let Some(OplogEntry::Create { parameters, .. }) = oplog.first() else {
        anyhow::bail!("retention timer owner has no Create entry");
    };
    assert!(
        storage
            .get_action(&ScheduleId::for_finished_invocation(&timer_crash_owner))
            .await?
            .is_none()
    );
    Ok(RetentionOwners {
        owned,
        request,
        fingerprint: metadata.fingerprint,
        suspended_owner,
        timer_crash_owner,
        timer_crash_fingerprint: AgentFingerprint(parameters.instance_id),
        timer_crash,
    })
}

async fn repair_retention_timers_after_restart(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    owners: &RetentionOwners,
) -> anyhow::Result<TestWorkerExecutor> {
    let RetentionOwners {
        owned,
        request,
        suspended_owner,
        timer_crash_owner,
        timer_crash_fingerprint,
        timer_crash,
        ..
    } = owners;
    let context = &fixture.context;
    let overrides = &fixture.overrides;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    // Also exercise cold-load repair of a missing timer for an older completed owner.
    storage
        .cancel(&ScheduleId::for_finished_invocation(owned))
        .await?;
    let mut expired = overrides.clone();
    expired.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = Duration::ZERO;
    }));
    let executor = start_with_overrides(deps, context, expired).await?;
    let mut timer_lookup = timer_crash.clone();
    timer_lookup.mode = ProtoInvocationMode::Lookup as i32;
    let _ = executor.invoke_agent_session(timer_lookup).await;
    wait_for_retention_deletion(&executor, timer_crash_owner)
        .await
        .expect("crash-before-insert did not repair the retention timer on load");
    assert!(
        executor
            .stored_oplog(&timer_crash_owner.agent_id)
            .await
            .is_empty()
    );
    let mut lookup = request.clone();
    lookup.mode = ProtoInvocationMode::Lookup as i32;
    // Deletion may cancel the lookup's response lease after cold hydration.
    let _ = executor.invoke_agent_session(lookup).await;
    wait_for_retention_deletion(&executor, owned)
        .await
        .expect("reconstructed finished owner was not retained for deletion");
    // Completed owners deleted; suspended promise owner remains without a deletion timer.
    assert!(executor.stored_oplog(&owned.agent_id).await.is_empty());
    assert!(executor.get_worker_metadata(suspended_owner).await.is_ok());
    assert!(
        storage
            .get_action(&ScheduleId::for_finished_invocation(suspended_owner))
            .await?
            .is_none()
    );
    let archive_id = ScheduleId::fresh();
    storage
        .insert(
            archive_id,
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1),
            ShardId::new(0),
            &serialize(&ScheduledAction::ArchiveOplog {
                account_id: context.account_id,
                owned_agent_id: timer_crash_owner.clone(),
                agent_mode: AgentMode::Durable,
                target_worker_fingerprint: *timer_crash_fingerprint,
                last_oplog_index: ARCHIVE_LAST_INDEX,
                next_after: Duration::from_secs(1),
            })
            .map_err(anyhow::Error::msg)?,
        )
        .await?;
    spin_until(
        SETTLE_TIMEOUT,
        "the archive action of the deleted owner to reach its acknowledgement",
        || async {
            Ok(
                if storage.get_action(&archive_id).await.unwrap().is_some() {
                    Err("the archive action is still scheduled".to_string())
                } else {
                    Ok(())
                },
            )
        },
    )
    .await
    .expect("archive action for a deleted owner was not acknowledged");
    assert!(
        executor
            .stored_oplog(&timer_crash_owner.agent_id)
            .await
            .is_empty()
    );
    Ok(executor)
}

async fn verify_old_timer_cannot_delete_replacement(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    owners: &RetentionOwners,
) -> anyhow::Result<()> {
    let RetentionOwners {
        owned,
        request,
        fingerprint,
        ..
    } = owners;
    let context = &fixture.context;
    let overrides = &fixture.overrides;
    let effects = &fixture.effects;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();

    // A retry after retention creates a new incarnation at the same T3 address.
    // Deliver an old timer after that Create; the replacement must remain intact.
    let mut expired_replacement = overrides.clone();
    expired_replacement.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = Duration::ZERO;
    }));
    let release_replacement_deletion = CancellationToken::new();
    expired_replacement.wrap_scheduler_storage = Some(
        Arc::new(PausedScheduler {
            release: release_replacement_deletion.clone(),
            invocation_wake: Default::default(),
            acknowledged: Default::default(),
        })
        .wrap_scheduler_storage(),
    );
    let executor = start_with_overrides(deps, context, expired_replacement).await?;
    let mut replacement_request = request.clone();
    replacement_request.external_tool.as_mut().unwrap().input = fixture
        .call(&executor, "retention-replacement", "retention-replacement")
        .await?
        .request
        .external_tool
        .unwrap()
        .input;
    executor.invoke_agent_session(replacement_request).await?;
    let replacement = executor.get_worker_metadata(owned).await?;
    assert_ne!(*fingerprint, replacement.fingerprint);
    assert_eq!(replacement.status, AgentStatus::Idle);
    assert!(
        executor
            .stored_oplog(&owned.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
    );
    let action = ScheduledAction::DeleteFinishedInvocation {
        owned_agent_id: owned.clone(),
        fingerprint: *fingerprint,
    };
    storage
        .cancel(&ScheduleId::for_finished_invocation(owned))
        .await?;
    let now = jiff::Timestamp::now();
    let assignment = ShardAssignment::unexpiring(1, [ShardId::new(0)]);
    storage
        .insert(
            ScheduleId::for_finished_invocation(owned),
            now,
            ShardId::new(0),
            &serialize(&action).map_err(anyhow::Error::msg)?,
        )
        .await?;
    release_replacement_deletion.cancel();
    spin_until(
        SETTLE_TIMEOUT,
        "the stale retention action to reach its acknowledgement",
        || async {
            Ok(if storage.count_due(now, &assignment).await.unwrap() != 0 {
                Err("a retention action is still due".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await
    .expect("stale retention action was not acknowledged");
    assert_eq!(
        executor.get_worker_metadata(owned).await?.fingerprint,
        replacement.fingerprint
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    Ok(())
}

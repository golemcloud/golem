// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::support::{
    NativeOrderEffectGate, RustProviderFixture, filesystem_tool_input, set_tool_filesystem_access,
    string_input,
};
use super::*;
use golem_api_grpc::proto::golem::worker::{ExternalToolInvocation, InvocationAccepted};
use golem_common::base_model::InvocationAncestors;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::rpc::{Rpc, RpcError};
use golem_worker_executor::services::{HasShardService, UsesAllDeps};
use golem_worker_executor_test_utils::{EmulatedWorkerService, RpcDecorator, WorkerServiceOptions};
use test_r::{test, timeout};

#[derive(Default)]
struct RemoteToolAdmission {
    remote: std::sync::Mutex<Option<Arc<dyn Rpc>>>,
    requests: std::sync::Mutex<Vec<InvocationStart>>,
}

#[async_trait::async_trait]
impl RpcDecorator for RemoteToolAdmission {
    async fn admit_external_tool(
        &self,
        _inner: &dyn Rpc,
        request: InvocationStart,
    ) -> Result<InvocationAccepted, RpcError> {
        let remote = self
            .remote
            .lock()
            .unwrap()
            .clone()
            .expect("remote RPC installed");
        self.requests.lock().unwrap().push(request.clone());
        remote.admit_external_tool(request).await
    }
}

#[test]
#[timeout("3m")]
async fn remote_tool_trigger_stdin_detaches_at_acceptance_and_preserves_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let admission = Arc::new(RemoteToolAdmission::default());
    let gate = Arc::new(NativeOrderEffectGate::default());
    let http = start_native_order_http_server(Some(gate.clone())).await;
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            wrap_rpc: Some(admission.clone().wrap_rpc()),
            ..TestExecutorOverrides::default().with_worker_service(&service)
        },
    )
    .await?;
    let mut deployment = fixture.provider_deployment();
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    fixture.deploy(deployment);
    let agent_key = agent_key!("ToolStreamingCaller", "remote-trigger-input");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent_key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let remote = service.remote_rpc(
        fixture
            .executor
            .active_agent(&owner)
            .await
            .unwrap()
            .primary()
            .all()
            .shard_service(),
        fixture.environment_state.clone(),
    );
    *admission.remote.lock().unwrap() = Some(Arc::new(remote));
    // Cross attachment buffers, with a checksum sensitive to both byte order and position.
    let bytes: Vec<u8> = (0..73_117).map(|i| ((i * 17 + 29) % 251) as u8).collect();
    gate.hold_next.store(true, Ordering::SeqCst);
    let id = within(
        CALL_TIMEOUT,
        "the stdin trigger caller to return without waiting for the blocked tool",
        fixture.executor.invoke_and_await_agent(
            &fixture.caller,
            &agent_key,
            "trigger_input",
            data_value!(bytes.clone(), false, false, "read"),
        ),
    )
    .await??
    .into_typed::<String>()?;
    let owned: OwnedInvocationId = id.parse().map_err(anyhow::Error::msg)?;
    assert_eq!(owned.owner(), &InvocationOwner::Agent(owner.agent_id));
    within(
        SETTLE_TIMEOUT,
        "the detached stdin tool to reach its HTTP effect after EOF",
        gate.arrived.notified(),
    )
    .await?;
    let expected_ancestors = {
        let requests = admission.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        let tool = request.external_tool.as_ref().unwrap();
        assert_eq!(tool.command_path, ["read-input"]);
        assert!(tool.stdin);
        assert!(!request.durable_input_mappings.is_empty());
        assert!(request.requires_own_record);
        assert_eq!(request.mode, ProtoInvocationMode::Schedule as i32);
        let ancestors: InvocationAncestors = request.ancestors.clone().unwrap().try_into().unwrap();
        assert!(
            ancestors.lists(&owner.agent_id),
            "the trigger retains its caller's call tree"
        );
        ancestors.to_public()
    };
    assert!(
        service
            .session_evidence()
            .session_requests
            .load(Ordering::SeqCst)
            > 0,
        "admission crosses the production remote worker proxy"
    );
    let pending = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    let accepted = pending.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::PendingAgentInvocation(pending)
            if matches!(&pending.invocation, PublicAgentInvocation::ExternalTool(tool) if tool.invocation_id == owned.id()) => Some(pending),
        _ => None,
    }).expect("the remote tool acceptance is persisted");
    assert_eq!(
        accepted.ancestors, expected_ancestors,
        "remote admission must persist the caller's call tree"
    );
    assert_eq!(pending.invocation(&owned.id()).started.len(), 1);
    assert!(
        pending.invocation(&owned.id()).terminals.is_empty(),
        "acceptance returned while the tool is still blocked"
    );
    gate.release.notify_one();
    let result = within(
        CALL_TIMEOUT,
        "the detached stdin tool result",
        fixture.executor.invoke_and_await_agent(
            &fixture.caller,
            &agent_key,
            "await_trigger",
            data_value!(id),
        ),
    )
    .await??
    .into_typed::<String>()?;
    let checksum: u64 = bytes
        .iter()
        .zip(1_u64..)
        .map(|(byte, position)| u64::from(*byte) * position)
        .sum();
    assert_eq!(result, format!("{}:{checksum}", bytes.len()));
    assert_eq!(http.effects.load(Ordering::SeqCst), 1);
    assert_eq!(gate.attempts.load(Ordering::SeqCst), 1);
    spin_until(
        SETTLE_TIMEOUT,
        "the remote stdin trigger to settle",
        || async {
            let history = fixture
                .executor
                .get_oplog(&owner, OplogIndex::INITIAL)
                .await?;
            Ok(OplogShape::of(&history)
                .ensure_settled()
                .map_err(|error| error.to_string()))
        },
    )
    .await?;
    let history = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    assert_eq!(history.invocation(&owned.id()).started.len(), 1);
    assert_eq!(history.invocation(&owned.id()).terminals.len(), 1);
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn remote_tool_admission_detaches_at_acceptance_and_the_tool_finishes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let gate = Arc::new(NativeOrderEffectGate::default());
    let http = start_native_order_http_server(Some(gate.clone())).await;
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default().with_worker_service(&service),
    )
    .await?;
    let mut deployment = fixture.provider_deployment();
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let agent_key = agent_key!("ToolStreamingCaller", "remote-trigger");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent_key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let fingerprint = fixture
        .executor
        .get_worker_metadata(&owner)
        .await?
        .fingerprint;
    let remote = service.remote_rpc(
        fixture
            .executor
            .active_agent(&owner)
            .await
            .unwrap()
            .primary()
            .all()
            .shard_service(),
        fixture.environment_state.clone(),
    );
    let key = IdempotencyKey::fresh();
    let request_key =
        InvocationRequestKey::external(fixture.executor.idempotency_scope(), Some(&key));
    let input = filesystem_tool_input(vec![string_input("value", "native-order")]);
    gate.hold_next.store(true, Ordering::SeqCst);
    let accepted = within(
        CALL_TIMEOUT,
        "remote admission without waiting for the blocked tool",
        remote.admit_external_tool(InvocationStart {
            target: Some(id_target(&owner)),
            environment_id: Some(owner.environment_id.into()),
            component_owner_account_id: Some(fixture.context.account_id.into()),
            expected_callee_fingerprint: Some(fingerprint.0.into()),
            caller: Some(callers::account(fixture.context.account_id).into()),
            auth_ctx: Some(fixture.executor.auth_ctx().into()),
            idempotency_key: Some(key.into()),
            request_key: Some(request_key.into()),
            mode: ProtoInvocationMode::Schedule as i32,
            requires_own_record: true,
            external_tool: Some(ExternalToolInvocation {
                tool_name: "streaming".into(),
                command_path: vec!["no-stream".into()],
                input: Some(input.try_into().map_err(anyhow::Error::msg)?),
                ..Default::default()
            }),
            ..Default::default()
        }),
    )
    .await??;
    within(
        SETTLE_TIMEOUT,
        "the detached tool effect",
        gate.arrived.notified(),
    )
    .await?;
    assert!(
        service
            .session_evidence()
            .session_requests
            .load(Ordering::SeqCst)
            > 0
    );
    let id = OwnedInvocationId::new(
        InvocationOwner::Agent(owner.agent_id),
        accepted
            .idempotency_key
            .expect("accepted invocation ID")
            .into(),
    );
    gate.release.notify_one();
    let result = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_key,
            "await_trigger",
            data_value!(id.to_string()),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "no-stream:native-order");
    assert_eq!(http.effects.load(Ordering::SeqCst), 1);
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

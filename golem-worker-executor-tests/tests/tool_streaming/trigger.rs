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

use super::support::{
    NativeOrderEffectGate, RustProviderFixture, set_tool_filesystem_access,
    started_method_as_parent, tool_invocation_parents,
};
use super::*;
use golem_api_grpc::proto::golem::worker::InvocationAccepted;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::oplog::payload::types::SerializableRpcError;
use golem_common::model::oplog::{
    HostResponseGolemToolInvocationAccepted, HostResponseGolemToolStartPreparation,
};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::rpc::{Rpc, RpcError};
use golem_worker_executor_test_utils::{RpcDecorator, Teardown};
use test_r::test;

const TRIGGER_FN: &str = "golem::tool::host::tool-rpc::trigger";
const PREPARE_TRIGGER_FN: &str = "golem::tool::internal::prepare-start";

mod input;
mod retries;
mod updated_await;

#[derive(Clone, Copy)]
enum TriggerRejection {
    NotRegistered,
    NotBound,
    InvalidCommand,
}

impl TriggerRejection {
    fn guest_error(self) -> &'static str {
        match self {
            Self::NotRegistered => "not-found",
            Self::NotBound => "denied",
            Self::InvalidCommand => "invalid-command-path",
        }
    }

    fn matches_error(self, error: &SerializableToolRpcError) -> bool {
        match (self, error) {
            (Self::NotRegistered, SerializableToolRpcError::NotFound(_))
            | (Self::NotBound, SerializableToolRpcError::Denied(_)) => true,
            (Self::InvalidCommand, SerializableToolRpcError::RemoteToolError(error)) => {
                matches!(error.as_ref(), SerializableToolError::InvalidCommandPath(path) if path == &["missing-command"])
            }
            _ => false,
        }
    }
}

fn assert_trigger_rejection_boundary(
    history: &[PublicOplogEntryWithIndex],
    rejection: TriggerRejection,
) -> anyhow::Result<()> {
    let preparations = history.starts_of(PREPARE_TRIGGER_FN);
    assert_eq!(preparations.len(), 1);
    let preparation = history.call(preparations[0].oplog_index);
    assert_eq!(preparation.terminal_count(), 1);
    assert!(
        preparation.deliveries.is_empty(),
        "preparation is markerless"
    );
    assert!(preparation.discards.is_empty(), "preparation is markerless");
    let prepared = preparation.end_response::<HostResponseGolemToolStartPreparation>()?;
    match rejection {
        TriggerRejection::InvalidCommand => assert!(
            prepared.result.is_ok(),
            "command validation must reject only after successful preparation"
        ),
        _ => assert!(rejection.matches_error(&prepared.result.unwrap_err())),
    }

    let triggers = history.starts_of(TRIGGER_FN);
    assert_eq!(triggers.len(), 1, "replay must not append a second trigger");
    let trigger = history.call(triggers[0].oplog_index);
    assert_eq!(trigger.terminal_count(), 1);
    let response = trigger.end_response::<HostResponseGolemToolInvocationAccepted>()?;
    let error = response.result.unwrap_err();
    assert!(match (rejection, error) {
        (TriggerRejection::NotRegistered, SerializableRpcError::NotFound { .. })
        | (TriggerRejection::NotBound, SerializableRpcError::Denied { .. }) => true,
        (TriggerRejection::InvalidCommand, SerializableRpcError::RemoteToolError { error }) =>
            matches!(error.as_ref(), SerializableToolError::InvalidCommandPath(path) if path == &["missing-command"]),
        _ => false,
    });
    assert_eq!(trigger.deliveries.len(), 1, "the typed error is delivered");
    assert!(trigger.discards.is_empty());
    assert!(preparation.ends[0].oplog_index < triggers[0].oplog_index);
    assert!(trigger.ends[0].oplog_index < trigger.deliveries[0].oplog_index);
    assert_eq!(history.method_starts("trigger_command").len(), 1);
    let finished = history
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(finished) if finished.method_name.as_deref() == Some("trigger_command")))
        .expect("the caller returns its typed rejection");
    assert!(
        trigger.deliveries[0].oplog_index < finished.oplog_index,
        "the final host completion is delivered before the caller returns"
    );
    Ok(())
}

async fn rejected_trigger_survives_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    rejection: TriggerRejection,
) -> anyhow::Result<()> {
    let gate = Arc::new(AcceptedToolGate::default());
    let http = start_native_order_http_server(None).await;
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            wrap_rpc: Some(gate.clone().wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let deployment = fixture.provider_deployment();
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    match rejection {
        TriggerRejection::NotRegistered => fixture.undeploy(),
        TriggerRejection::NotBound => {
            let mut unbound = deployment.clone();
            unbound.tool_bindings.clear();
            fixture.deploy(unbound);
        }
        TriggerRejection::InvalidCommand => fixture.deploy(deployment.clone()),
    }
    let key = agent_key!("ToolStreamingCaller", "rejected-trigger");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let command = match rejection {
        TriggerRejection::InvalidCommand => "missing-command",
        _ => "no-stream",
    };
    let invocation_key = IdempotencyKey::fresh();
    let result = fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &key,
            &invocation_key,
            "trigger_command",
            data_value!(command, "native-order"),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(result, Err(rejection.guest_error().into()));
    let before = settled_trigger_history(&fixture.executor, &owner).await?;
    assert_trigger_rejection_boundary(&before, rejection)?;
    assert_eq!(gate.attempts.load(Ordering::SeqCst), 0);
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);

    // Make a new preparation produce a different outcome while the recorded rejection replays.
    match rejection {
        TriggerRejection::InvalidCommand => fixture.undeploy(),
        _ => fixture.deploy(deployment),
    }
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let probe = fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "replay_probe", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        probe, "replayed",
        "reconstruction completes without observer faults"
    );
    let replayed = fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &key,
            &invocation_key,
            "trigger_command",
            data_value!(command, "native-order"),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(replayed, result);
    let after = settled_trigger_history(&fixture.executor, &owner).await?;
    assert_trigger_rejection_boundary(&after, rejection)?;
    assert_eq!(
        gate.attempts.load(Ordering::SeqCst),
        0,
        "no redispatch on replay"
    );
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn unregistered_tool_trigger_delivers_typed_error_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rejected_trigger_survives_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        TriggerRejection::NotRegistered,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn unbound_tool_trigger_delivers_typed_error_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rejected_trigger_survives_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        TriggerRejection::NotBound,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn invalid_command_tool_trigger_delivers_typed_error_after_preparation_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rejected_trigger_survives_reconstruction(
        last_unique_id,
        deps,
        provider,
        caller,
        TriggerRejection::InvalidCommand,
    )
    .await
}

async fn settled_trigger_history(
    executor: &TestWorkerExecutor,
    owner: &OwnedAgentId,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    spin_until(
        SETTLE_TIMEOUT,
        "the trigger owner's settled history",
        || async {
            let oplog = executor.get_oplog(owner, OplogIndex::INITIAL).await?;
            Ok(OplogShape::of(&oplog)
                .ensure_settled()
                .map_err(|error| error.to_string()))
        },
    )
    .await?;
    executor.get_oplog(owner, OplogIndex::INITIAL).await
}

async fn denied_trigger(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    argument_only: bool,
) -> anyhow::Result<()> {
    let gate = Arc::new(AcceptedToolGate::default());
    let http = start_native_order_http_server(None).await;
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            wrap_rpc: Some(gate.clone().wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let denial = if argument_only {
        "tool(?env/streaming) @ * : invoke : no-stream native-order"
    } else {
        "tool(?env/streaming) @ * : invoke : no-stream *"
    };
    fixture.caller = fixture
        .executor
        .component_dep(&fixture.context.default_environment_id, caller)
        .unique()
        .name("trigger-policy")
        .update_agent_provision_config("ToolStreamingCaller", |config| {
            config
                .initial_permissions
                .lower_bound
                .negative
                .push(parse_polymorphic_permission(denial).unwrap());
        })
        .store()
        .await?;
    let deployment = fixture.provider_deployment();
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    fixture.deploy(deployment);
    let key = agent_key!("ToolStreamingCaller", "denied-trigger");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let result = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &key,
            "trigger_command",
            data_value!("no-stream", "native-order"),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(result, Err("denied".into()));
    assert_eq!(
        gate.attempts.load(Ordering::SeqCst),
        0,
        "denial precedes target admission"
    );
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    let denied_history = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    assert!(!denied_history.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(pending) if matches!(&pending.invocation, PublicAgentInvocation::ExternalTool(_)))));
    let (command, value, expected) = if argument_only {
        ("no-stream", "allowed", "no-stream:allowed")
    } else {
        ("cacheable", "native-order", "cacheable:native-order")
    };
    let id = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &key,
            "trigger_command",
            data_value!(command, value),
        )
        .await?
        .into_typed::<Result<String, String>>()?
        .map_err(anyhow::Error::msg)?;
    let result = fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "await_trigger", data_value!(id))
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        result, expected,
        "a different command or argument remains allowed"
    );
    assert_eq!(gate.attempts.load(Ordering::SeqCst), 1);
    settled_trigger_history(&fixture.executor, &owner).await?;
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "replay_probe", data_value!())
        .await?;
    assert_eq!(
        gate.attempts.load(Ordering::SeqCst),
        1,
        "completed denial and acceptance replay without redispatch"
    );
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    settled_trigger_history(&fixture.executor, &owner).await?;
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn denied_tool_trigger_command_does_not_admit_a_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    denied_trigger(last_unique_id, deps, provider, caller, false).await
}

#[test]
#[timeout("3m")]
async fn denied_tool_trigger_argument_does_not_admit_a_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    denied_trigger(last_unique_id, deps, provider, caller, true).await
}

#[test]
#[timeout("3m")]
async fn read_only_tool_triggers_require_distinct_own_records(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let gate = Arc::new(AcceptedToolGate::default());
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            wrap_rpc: Some(gate.clone().wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let deployment = fixture.provider_deployment();
    let tool = ToolName::try_from("streaming").unwrap();
    let definition = &deployment.registered_tools[&tool].registration.definition;
    let command = definition
        .commands
        .nodes
        .iter()
        .find(|node| node.name == "cacheable")
        .unwrap();
    assert!(
        command
            .body
            .as_ref()
            .unwrap()
            .annotations
            .as_ref()
            .unwrap()
            .read_only
    );
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    fixture.deploy(deployment);
    let key = agent_key!("ToolStreamingCaller", "read-only-tool-trigger");
    let owner = fixture
        .executor
        .start_agent(&fixture.caller.id, key.clone())
        .await?;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let id = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &key,
                "trigger_command",
                data_value!("cacheable", "same-input"),
            )
            .await?
            .into_typed::<Result<String, String>>()?
            .map_err(anyhow::Error::msg)?;
        let output = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &key,
                "await_trigger",
                data_value!(id.clone()),
            )
            .await?
            .into_typed::<String>()?;
        assert_eq!(output, "cacheable:same-input");
        ids.push(
            id.parse::<OwnedInvocationId>()
                .map_err(anyhow::Error::msg)?,
        );
    }
    assert_ne!(ids[0], ids[1]);
    assert_eq!(gate.attempts.load(Ordering::SeqCst), 2);
    assert!(
        gate.accepted
            .lock()
            .unwrap()
            .iter()
            .all(|(request, _)| request.requires_own_record)
    );
    let oplog = settled_trigger_history(&fixture.executor, &owner).await?;
    for id in &ids {
        assert_eq!(
            oplog.invocation(&id.id()).started.len(),
            1,
            "a read-only trigger owns an execution record"
        );
        assert_eq!(oplog.invocation(&id.id()).terminals.len(), 1);
    }
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[derive(Default)]
struct AcceptedToolGate {
    attempts: AtomicUsize,
    hold: std::sync::atomic::AtomicBool,
    accepted: std::sync::Mutex<Vec<(InvocationStart, InvocationAccepted)>>,
    arrived: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl RpcDecorator for AcceptedToolGate {
    async fn admit_external_tool(
        &self,
        inner: &dyn Rpc,
        request: InvocationStart,
    ) -> Result<InvocationAccepted, RpcError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let response = inner.admit_external_tool(request.clone()).await?;
        self.accepted
            .lock()
            .unwrap()
            .push((request, response.clone()));
        if self.hold.swap(false, Ordering::SeqCst) {
            self.arrived.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(response)
    }
}

#[derive(Clone, Copy)]
enum ActivationChange {
    Removed,
    Replaced,
}

async fn repair_pending_acceptance(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    change: ActivationChange,
) -> anyhow::Result<()> {
    let gate = Arc::new(AcceptedToolGate::default());
    gate.hold.store(true, Ordering::SeqCst);
    let http = start_native_order_http_server(None).await;
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            wrap_rpc: Some(gate.clone().wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let mut deployment = fixture.provider_deployment();
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    fixture.deploy(deployment.clone());
    let key = agent_key!("ToolStreamingCaller", "repair-pending-trigger");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation_key = IdempotencyKey::fresh();
    let calling = tokio::spawn({
        let executor = fixture.executor.clone();
        let component = fixture.caller.clone();
        let key = key.clone();
        let invocation_key = invocation_key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &key,
                    &invocation_key,
                    "trigger_scalar",
                    data_value!("native-order"),
                )
                .await
        }
    });
    within(
        SETTLE_TIMEOUT,
        "target acceptance before the caller's trigger End",
        gate.arrived.notified(),
    )
    .await?;
    let accepted = gate.accepted.lock().unwrap()[0].1.clone();
    let child: InvocationId = accepted.idempotency_key.unwrap().into();
    let before = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    assert!(before.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(pending) if matches!(&pending.invocation, PublicAgentInvocation::ExternalTool(tool) if tool.invocation_id == child))));
    assert!(
        before.invocation(&child).started.is_empty(),
        "the target is pending behind its caller, not already executing"
    );
    let starts = before.starts_of(TRIGGER_FN);
    assert_eq!(starts.len(), 1);
    let trigger_start = starts[0].oplog_index;
    assert!(!before.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == trigger_start)), "the crash must leave acceptance incomplete in the caller");
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    match change {
        ActivationChange::Removed => fixture.undeploy(),
        ActivationChange::Replaced => {
            let replacement = ToolSource::Host {
                host_tool_id: "mcp-import".to_string().try_into().unwrap(),
                implementation_version: "changed-after-acceptance".into(),
            };
            deployment
                .registered_tools
                .get_mut(&tool)
                .unwrap()
                .registration
                .source = replacement;
            fixture.deploy(deployment);
        }
    }
    fixture.executor = fixture
        .executor
        .abort_and_restart(calling, Teardown::Drop)
        .await?;
    let id = within(
        CALL_TIMEOUT,
        "repair of the accepted pending trigger",
        fixture.executor.invoke_and_await_agent_with_key(
            &fixture.caller,
            &key,
            &invocation_key,
            "trigger_scalar",
            data_value!("native-order"),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(
        id,
        OwnedInvocationId::new(InvocationOwner::Agent(owner.agent_id), child).to_string()
    );
    let value = fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "await_trigger", data_value!(id))
        .await?
        .into_typed::<String>()?;
    assert_eq!(value, "no-stream:native-order");
    assert_eq!(http.effects.load(Ordering::SeqCst), 1);
    {
        let requests = gate.accepted.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "one initial admission and one incomplete-call repair"
        );
        assert_eq!(requests[0].0.request_key, requests[1].0.request_key);
        assert_eq!(requests[0].0.idempotency_key, requests[1].0.idempotency_key);
        assert_eq!(
            requests[0].0.ancestors, requests[1].0.ancestors,
            "repair retains the original call tree"
        );
        let ancestors: golem_common::base_model::InvocationAncestors =
            requests[0].0.ancestors.clone().unwrap().try_into().unwrap();
        assert!(ancestors.lists(&owner.agent_id));
        assert_eq!(
            requests[0].0.external_tool, requests[1].0.external_tool,
            "repair retains the prepared activation and input"
        );
        assert_eq!(requests[0].1.idempotency_key, requests[1].1.idempotency_key);
    }
    spin_until(
        SETTLE_TIMEOUT,
        "the repaired invocation's settled history",
        || async {
            let oplog = fixture
                .executor
                .get_oplog(&owner, OplogIndex::INITIAL)
                .await?;
            Ok(OplogShape::of(&oplog)
                .ensure_settled()
                .map_err(|error| error.to_string()))
        },
    )
    .await?;
    let after = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    assert_eq!(after.invocation(&child).started.len(), 1);
    assert_eq!(after.invocation(&child).terminals.len(), 1);
    assert_eq!(
        after.starts_of(TRIGGER_FN).len(),
        1,
        "repair completes the original durable Start"
    );
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn incomplete_tool_trigger_repairs_pending_acceptance_after_activation_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    repair_pending_acceptance(
        last_unique_id,
        deps,
        provider,
        caller,
        ActivationChange::Removed,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn incomplete_tool_trigger_repairs_pending_acceptance_after_activation_replacement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    repair_pending_acceptance(
        last_unique_id,
        deps,
        provider,
        caller,
        ActivationChange::Replaced,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn incomplete_tool_trigger_repairs_acceptance_after_the_target_completed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let type_id = fixture.tools.deployment.registered_tools[&tool].type_id;
    fixture.environment.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        type_id,
    );
    let gate = Arc::new(AcceptedToolGate::default());
    gate.hold.store(true, Ordering::SeqCst);
    let mut overrides = fixture.overrides.clone();
    overrides.wrap_rpc = Some(gate.clone().wrap_rpc());
    let executor = executor.restart_with(Teardown::Drop, overrides).await?;
    let call = fixture
        .call(
            &executor,
            &IdempotencyKey::fresh().value,
            "trigger-native-order",
        )
        .await?;
    let invoking = tokio::spawn({
        let executor = executor.clone();
        let request = call.request.clone();
        async move { executor.invoke_agent_session(request).await }
    });
    within(
        SETTLE_TIMEOUT,
        "standalone child acceptance before the caller trigger End",
        gate.arrived.notified(),
    )
    .await?;
    let accepted = gate.accepted.lock().unwrap()[0].1.clone();
    let child: InvocationId = accepted.idempotency_key.unwrap().into();
    let child_owner = OwnedAgentId::new(
        fixture.context.default_environment_id,
        &golem_common::model::AgentId::standalone_tool_invocation(
            fixture.context.default_environment_id,
            type_id,
            child,
        ),
    );
    spin_until(
        SETTLE_TIMEOUT,
        "the accepted target to complete while its caller remains parked",
        || async {
            let oplog = executor
                .get_oplog(&child_owner, OplogIndex::INITIAL)
                .await?;
            Ok(OplogShape::of(&oplog)
                .invocations(&[child])
                .ensure_settled()
                .map_err(|error| error.to_string()))
        },
    )
    .await?;
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    let before = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let starts = before.starts_of(TRIGGER_FN);
    assert_eq!(starts.len(), 1);
    let trigger_start = starts[0].oplog_index;
    assert!(!before.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == trigger_start)));
    let executor = executor.abort_and_restart(invoking, Teardown::Drop).await?;
    let result = within(
        CALL_TIMEOUT,
        "repair to return the completed target's original handle",
        call.result(&executor),
    )
    .await??;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("expected standalone result");
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("standalone caller failed: {result:?}");
    };
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String(format!(
            "{}\n{}",
            OwnedInvocationId::new(InvocationOwner::Tool(tool.clone()), call.invocation_id),
            OwnedInvocationId::new(InvocationOwner::Tool(tool), child)
        ))
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.effect_gate.attempts.load(Ordering::SeqCst),
        1,
        "completed target repair must not touch HTTP again"
    );
    {
        let requests = gate.accepted.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0.request_key, requests[1].0.request_key);
        assert_eq!(requests[0].1.idempotency_key, requests[1].1.idempotency_key);
    }
    let target_history = executor
        .get_oplog(&child_owner, OplogIndex::INITIAL)
        .await?;
    OplogShape::of(&target_history)
        .invocations(&[child])
        .assert_settled();
    let caller_history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    OplogShape::of(&caller_history)
        .invocations(&[call.invocation_id])
        .assert_settled();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

async fn detached_trigger(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    reconstruct: bool,
) -> anyhow::Result<()> {
    let gate = Arc::new(NativeOrderEffectGate::default());
    let http = start_native_order_http_server(Some(gate.clone())).await;
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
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
    let key = agent_key!("ToolStreamingCaller", "detached-trigger");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    gate.hold_next.store(true, Ordering::SeqCst);
    let triggered = tokio::spawn({
        let executor = fixture.executor.clone();
        let component = fixture.caller.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &key,
                    "trigger_scalar",
                    data_value!("native-order"),
                )
                .await
        }
    });
    within(
        SETTLE_TIMEOUT,
        "triggered HTTP effect to block",
        gate.arrived.notified(),
    )
    .await?;
    // The guest dropped the handle before returning. The external effect is still held here.
    let id = within(
        CALL_TIMEOUT,
        "trigger caller to return before the tool",
        triggered,
    )
    .await???
    .into_typed::<String>()?;
    let owned: OwnedInvocationId = id.parse().map_err(anyhow::Error::msg)?;
    assert_eq!(owned.owner(), &InvocationOwner::Agent(owner.agent_id));
    assert_eq!(http.effects.load(Ordering::SeqCst), 1);

    let executor = if reconstruct {
        fixture.executor.restart(Teardown::Drop).await?
    } else {
        fixture.executor
    };
    gate.release.notify_one();
    for _ in 0..2 {
        let result = within(
            CALL_TIMEOUT,
            "a rebuilt shared invocation handle to observe tool success",
            executor.invoke_and_await_agent(
                &fixture.caller,
                &key,
                "await_trigger",
                data_value!(id.clone()),
            ),
        )
        .await??
        .into_typed::<String>()?;
        assert_eq!(result, "no-stream:native-order");
    }
    // Re-entering the reconstructed caller replays the accepted trigger, not a second effect.
    let contents = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &key,
            "read_owner_file",
            data_value!("/native-tool-order.log"),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(contents, "T");
    assert_eq!(http.effects.load(Ordering::SeqCst), 1);
    spin_until(
        SETTLE_TIMEOUT,
        "the reconstructed owner's settled history",
        || async {
            let oplog = executor.get_oplog(&owner, OplogIndex::INITIAL).await?;
            Ok(OplogShape::of(&oplog)
                .ensure_settled()
                .map_err(|error| error.to_string()))
        },
    )
    .await?;
    let oplog = executor.get_oplog(&owner, OplogIndex::INITIAL).await?;
    let invocation = oplog.invocation(&owned.id());
    assert_eq!(invocation.started.len(), 1, "one accepted tool execution");
    assert_eq!(invocation.terminals.len(), 1, "one recorded tool result");
    let parents = tool_invocation_parents(&oplog, owned.id());
    assert!(
        !parents.is_empty(),
        "the tool invocation is in the owner's oplog"
    );
    let triggering = started_method_as_parent(&oplog, &owner.agent_id, "trigger_scalar");
    for parent in parents {
        assert_eq!(
            parent,
            Some(triggering.clone()),
            "the triggered tool invocation names the invocation that triggered it"
        );
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn agent_tool_trigger_returns_before_completion_and_drop_does_not_cancel(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    detached_trigger(last_unique_id, deps, provider, caller, false).await
}

#[test]
#[timeout("3m")]
async fn accepted_tool_trigger_survives_executor_reconstruction_with_one_effect(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    detached_trigger(last_unique_id, deps, provider, caller, true).await
}

#[test]
#[timeout("3m")]
async fn standalone_and_nested_descendant_triggers_allocate_fresh_tool_owners(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        fixture.tools.deployment.registered_tools[&tool].type_id,
    );
    for (index, command) in ["trigger-native-order", "nested-trigger-native-order"]
        .into_iter()
        .enumerate()
    {
        let call = fixture
            .call(&executor, &IdempotencyKey::fresh().value, command)
            .await?;
        let result = call.result(&executor).await?;
        let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
            anyhow::bail!("expected standalone probe tool result");
        };
        let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
        let PublicExternalToolResult::Success(result) = result else {
            anyhow::bail!("standalone probe failed: {result:?}");
        };
        let Some(SchemaValue::String(report)) = result.result.map(|value| value.into_parts().1)
        else {
            anyhow::bail!("expected invocation ID report");
        };
        let ids = report
            .lines()
            .map(str::parse::<OwnedInvocationId>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(anyhow::Error::msg)?;
        assert_eq!(ids.len(), index + 2);
        assert_eq!(
            ids[0],
            OwnedInvocationId::new(InvocationOwner::Tool(tool.clone()), call.invocation_id)
        );
        for id in &ids {
            assert_eq!(id.owner(), &InvocationOwner::Tool(tool.clone()));
            assert_ne!(
                id.to_string().split_once('.').unwrap().0,
                call.owned.agent_id.to_string()
            );
        }
        let child = ids.last().unwrap();
        assert!(
            ids[..ids.len() - 1]
                .iter()
                .all(|parent| parent.id() != child.id())
        );
        let child_owner = OwnedAgentId::new(
            fixture.context.default_environment_id,
            &golem_common::model::AgentId::standalone_tool_invocation(
                fixture.context.default_environment_id,
                fixture.tools.deployment.registered_tools[&tool].type_id,
                child.id(),
            ),
        );
        assert_ne!(
            child_owner, call.owned,
            "a trigger must allocate an independent owner"
        );
        spin_until(
            SETTLE_TIMEOUT,
            "the fresh descendant owner's completed invocation",
            || async {
                let oplog = executor
                    .get_oplog(&child_owner, OplogIndex::INITIAL)
                    .await?;
                Ok(OplogShape::of(&oplog)
                    .invocations(&[child.id()])
                    .ensure_settled()
                    .map_err(|error| error.to_string()))
            },
        )
        .await?;
        spin_until(
            SETTLE_TIMEOUT,
            "independent descendant tool effect",
            || async {
                Ok(if fixture.effects.load(Ordering::SeqCst) == index + 1 {
                    Ok(())
                } else {
                    Err("effect not observed".into())
                })
            },
        )
        .await?;
    }
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 2);
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn a_hosted_nested_descendant_trigger_keeps_the_hosting_agent_owner(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let http = start_native_order_http_server(None).await;
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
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
    let key = agent_key!("ToolStreamingCaller", "hosted-nested-trigger");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let report = fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "nested_trigger_probe", data_value!())
        .await?
        .into_typed::<String>()?;
    let ids = report
        .lines()
        .map(str::parse::<OwnedInvocationId>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(anyhow::Error::msg)?;
    assert_eq!(ids.len(), 3);
    for id in &ids {
        assert_eq!(id.owner(), &InvocationOwner::Agent(owner.agent_id));
    }
    assert_ne!(ids[2].id(), ids[0].id());
    assert_ne!(ids[2].id(), ids[1].id());
    let value = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &key,
            "await_trigger",
            data_value!(ids[2].to_string()),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(value, "no-stream:native-order");
    assert_eq!(http.effects.load(Ordering::SeqCst), 1);
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

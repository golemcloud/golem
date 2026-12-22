// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::support::{
    RustProviderFixture, set_tool_filesystem_access, started_method_as_parent,
    tool_invocation_parents,
};
use super::*;
use golem_api_grpc::proto::golem::worker::InvocationAccepted;
use golem_common::model::caller::Caller;
use golem_common::model::oplog::payload::types::SerializableRpcError;
use golem_common::model::oplog::{
    HostRequestGolemToolSchedule, HostResponseGolemToolInvocationAccepted,
    HostResponseGolemToolStartPreparation,
};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::rpc::{Rpc, RpcError};
use golem_worker_executor_test_utils::{RpcDecorator, Teardown};
use std::sync::atomic::AtomicBool;
use test_r::test;

const SCHEDULE_FN: &str = "golem::tool::host::tool-rpc::schedule";
const PREPARE_FN: &str = "golem::tool::internal::prepare-start";

#[derive(Default)]
struct ScheduleGate {
    hold: AtomicBool,
    arrived: tokio::sync::Notify,
    attempts: AtomicUsize,
    accepted: std::sync::Mutex<Vec<(InvocationStart, InvocationAccepted)>>,
}

#[async_trait::async_trait]
impl RpcDecorator for ScheduleGate {
    async fn admit_external_tool(
        &self,
        inner: &dyn Rpc,
        request: InvocationStart,
    ) -> Result<InvocationAccepted, RpcError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let accepted = inner.admit_external_tool(request.clone()).await?;
        self.accepted
            .lock()
            .unwrap()
            .push((request, accepted.clone()));
        if self.hold.swap(false, Ordering::SeqCst) {
            self.arrived.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(accepted)
    }
}

fn input(due: jiff::Timestamp, command: &str) -> TypedSchemaValue {
    data_value!(
        due.as_second(),
        due.subsec_nanosecond() as u32,
        command,
        "native-order"
    )
}

fn assert_pending(history: &[PublicOplogEntryWithIndex], id: InvocationId, due: jiff::Timestamp) {
    let pending = history.iter().filter_map(|entry| match &entry.entry {
        PublicOplogEntry::PendingAgentInvocation(pending)
            if matches!(&pending.invocation, PublicAgentInvocation::ExternalTool(tool) if tool.invocation_id == id) => Some(pending),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(pending.len(), 1, "exactly one durable target admission");
    assert!(
        pending[0].ancestors.is_empty(),
        "a schedule starts an independent call tree"
    );
    // The target rounds up to the oplog's millisecond precision, never before due.
    let deadline_millis = (due.as_nanosecond() + 999_999) / 1_000_000;
    assert_eq!(
        pending[0].not_before,
        Some(golem_common::model::Timestamp::from(
            u64::try_from(deadline_millis).unwrap()
        ))
    );
    assert!(
        history.invocation(&id).started.is_empty(),
        "future work must not start"
    );
}

async fn assert_executed_once(
    executor: &TestWorkerExecutor,
    target: &OwnedAgentId,
    id: InvocationId,
    due: jiff::Timestamp,
    effects: &AtomicUsize,
) -> anyhow::Result<()> {
    // Observe the oplog only: activating the target would hide a missing wake.
    spin_until(SETTLE_TIMEOUT, "scheduled tool execution", || async {
        let history = executor.get_oplog(target, OplogIndex::INITIAL).await?;
        Ok(if history.invocation(&id).terminals.len() == 1 {
            OplogShape::of(&history)
                .ensure_settled()
                .map_err(|error| error.to_string())
        } else {
            Err("scheduled invocation has no terminal".into())
        })
    })
    .await?;
    let history = executor.get_oplog(target, OplogIndex::INITIAL).await?;
    let invocation = history.invocation(&id);
    assert_eq!(invocation.started.len(), 1);
    assert_eq!(invocation.terminals.len(), 1);
    let PublicOplogEntry::AgentInvocationStarted(started) = &invocation.started[0].entry else {
        unreachable!()
    };
    assert!(
        started.timestamp
            >= due
                .to_string()
                .parse::<golem_common::model::Timestamp>()
                .unwrap()
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    Ok(())
}

async fn hosted_schedule(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    cancel: bool,
    repair: bool,
) -> anyhow::Result<()> {
    let gate = Arc::new(ScheduleGate::default());
    gate.hold.store(repair, Ordering::SeqCst);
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
    let mut deployment = fixture.provider_deployment();
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    fixture.deploy(deployment);
    let key = agent_key!("ToolStreamingCaller", "scheduled-tool");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(15);
    let invocation_key = IdempotencyKey::fresh();
    let invoking = tokio::spawn({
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
                    "schedule_command",
                    input(due, "no-stream"),
                )
                .await
        }
    });
    let id = if repair {
        within(
            SETTLE_TIMEOUT,
            "accepted schedule before caller End",
            gate.arrived.notified(),
        )
        .await?;
        let before = fixture
            .executor
            .get_oplog(&owner, OplogIndex::INITIAL)
            .await?;
        let call = before.call(before.starts_of(SCHEDULE_FN)[0].oplog_index);
        assert!(call.ends.is_empty());
        let accepted = gate.accepted.lock().unwrap()[0].1.clone();
        assert_pending(&before, accepted.idempotency_key.unwrap().into(), due);
        fixture.undeploy();
        fixture.executor = fixture
            .executor
            .abort_and_restart(invoking, Teardown::Drop)
            .await?;
        fixture
            .executor
            .invoke_and_await_agent_with_key(
                &fixture.caller,
                &key,
                &invocation_key,
                "schedule_command",
                input(due, "no-stream"),
            )
            .await?
    } else {
        invoking.await??
    }
    .into_typed::<Result<String, String>>()?
    .map_err(anyhow::Error::msg)?;
    let owned: OwnedInvocationId = id.parse().map_err(anyhow::Error::msg)?;
    assert_eq!(owned.owner(), &InvocationOwner::Agent(owner.agent_id));
    assert!(
        jiff::Timestamp::now() < due,
        "restart and checks must precede the deadline"
    );
    let history = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    assert_pending(&history, owned.id(), due);
    assert_eq!(
        tool_invocation_parents(&history, owned.id()),
        vec![Some(started_method_as_parent(
            &history,
            &owner.agent_id,
            "schedule_command"
        ))],
        "the scheduled tool invocation names the invocation that scheduled it"
    );
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    if cancel {
        let cancelled = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &key,
                "cancel_trigger",
                data_value!(id.clone()),
            )
            .await?
            .into_typed::<Result<bool, String>>()?;
        assert_eq!(cancelled, Ok(true));
    }
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    // A new invocation forces caller reconstruction, including the completed schedule call.
    fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "replay_probe", data_value!())
        .await?;
    assert_eq!(
        gate.accepted.lock().unwrap().len(),
        if repair { 2 } else { 1 },
        "completed replay must not contact the target"
    );
    if cancel {
        assert_eq!(
            fixture
                .executor
                .invoke_and_await_agent(
                    &fixture.caller,
                    &key,
                    "trigger_outcome",
                    data_value!(id.clone())
                )
                .await?
                .into_typed::<String>()?,
            "cancelled"
        );
        let wait = due - jiff::Timestamp::now();
        if wait.is_positive() {
            tokio::time::sleep(
                Duration::from_nanos(wait.as_nanos() as u64) + Duration::from_secs(1),
            )
            .await;
        }
        let history = fixture
            .executor
            .get_oplog(&owner, OplogIndex::INITIAL)
            .await?;
        assert!(history.invocation(&owned.id()).started.is_empty());
        assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    } else {
        assert_executed_once(&fixture.executor, &owner, owned.id(), due, &http.effects).await?;
        let value = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &key,
                "await_trigger",
                data_value!(id.clone()),
            )
            .await?
            .into_typed::<String>()?;
        assert_eq!(value, "no-stream:native-order");
    }
    let history = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    let preparations = history.starts_of(PREPARE_FN);
    assert_eq!(preparations.len(), 1);
    let preparation = history.call(preparations[0].oplog_index);
    assert!(preparation.deliveries.is_empty());
    assert!(preparation.discards.is_empty());
    let schedules = history.starts_of(SCHEDULE_FN);
    assert_eq!(schedules.len(), 1);
    let call = history.call(schedules[0].oplog_index);
    let PublicOplogEntry::Start(start) = &schedules[0].entry else {
        unreachable!()
    };
    let request = HostRequestGolemToolSchedule::from_value(start.request.as_ref().unwrap().value())
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(request.scheduled_time, due.into());
    assert!(!request.invocation.has_stdin);
    assert_eq!(call.terminal_count(), 1);
    assert_eq!(call.deliveries.len(), 1);
    assert!(call.discards.is_empty());
    assert_eq!(
        call.end_response::<HostResponseGolemToolInvocationAccepted>()?
            .result,
        Ok(owned)
    );
    if repair {
        let accepted = gate.accepted.lock().unwrap();
        assert_eq!(accepted.len(), 2);
        assert_eq!(accepted[0].0.request_key, accepted[1].0.request_key);
        assert_eq!(accepted[0].0.external_tool, accepted[1].0.external_tool);
        assert_eq!(accepted[0].0.schedule_at, accepted[1].0.schedule_at);
        assert_eq!(accepted[0].1.idempotency_key, accepted[1].1.idempotency_key);
    }
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn hosted_tool_schedule_survives_restart_before_deadline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    hosted_schedule(last_unique_id, deps, provider, caller, false, false).await
}

#[test]
#[timeout("3m")]
async fn cancelled_tool_schedule_replays_typed_cancelled_without_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    hosted_schedule(last_unique_id, deps, provider, caller, true, false).await
}

#[test]
#[timeout("3m")]
async fn incomplete_tool_schedule_repairs_original_deadline_and_activation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    hosted_schedule(last_unique_id, deps, provider, caller, false, true).await
}

#[test]
#[timeout("3m")]
async fn standalone_tool_schedule_commits_a_fresh_target_and_survives_restart(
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
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(15);
    let call = fixture
        .call(
            &executor,
            &IdempotencyKey::fresh().value,
            &format!(
                "schedule-native-order:{}:{}",
                due.as_second(),
                due.subsec_nanosecond()
            ),
        )
        .await?;
    let result = call.result(&executor).await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("expected standalone tool result")
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("standalone schedule failed: {result:?}")
    };
    let Some(SchemaValue::String(id)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected invocation ID")
    };
    let id: OwnedInvocationId = id.parse().map_err(anyhow::Error::msg)?;
    assert_eq!(id.owner(), &InvocationOwner::Tool(tool));
    let target = OwnedAgentId::new(
        fixture.context.default_environment_id,
        &golem_common::model::AgentId::standalone_tool_invocation(
            fixture.context.default_environment_id,
            type_id,
            id.id(),
        ),
    );
    assert_ne!(target, call.owned);
    assert_pending(
        &executor.get_oplog(&target, OplogIndex::INITIAL).await?,
        id.id(),
        due,
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    let executor = executor.restart(Teardown::Drop).await?;
    assert!(jiff::Timestamp::now() < due);
    fixture.release_wakes.cancel();
    assert_executed_once(&executor, &target, id.id(), due, &fixture.effects).await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Rejection {
    NotRegistered,
    NotBound,
    InvalidCommand,
    DeniedArgument,
}

impl Rejection {
    fn error(self) -> &'static str {
        match self {
            Self::NotRegistered => "not-found",
            Self::NotBound | Self::DeniedArgument => "denied",
            Self::InvalidCommand => "invalid-command-path",
        }
    }
    fn matches(self, error: &SerializableRpcError) -> bool {
        match (self, error) {
            (Self::NotRegistered, SerializableRpcError::NotFound { .. })
            | (Self::NotBound | Self::DeniedArgument, SerializableRpcError::Denied { .. }) => true,
            (Self::InvalidCommand, SerializableRpcError::RemoteToolError { error }) => {
                matches!(error.as_ref(), SerializableToolError::InvalidCommandPath(path) if path == &["missing-command"])
            }
            _ => false,
        }
    }
}

async fn rejected_schedule(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    rejection: Rejection,
) -> anyhow::Result<()> {
    let gate = Arc::new(ScheduleGate::default());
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
    if matches!(rejection, Rejection::DeniedArgument) {
        fixture.caller = fixture
            .executor
            .component_dep(&fixture.context.default_environment_id, caller)
            .unique()
            .name("schedule-policy")
            .update_agent_provision_config("ToolStreamingCaller", |config| {
                config.initial_permissions.lower_bound.negative.push(
                    golem_common::model::card::parse_polymorphic_permission(
                        "tool(?env/streaming) @ * : invoke : no-stream native-order",
                    )
                    .unwrap(),
                );
            })
            .store()
            .await?;
    }
    let deployment = fixture.provider_deployment();
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    match rejection {
        Rejection::NotRegistered => fixture.undeploy(),
        Rejection::NotBound => {
            let mut unbound = deployment.clone();
            unbound.tool_bindings.clear();
            fixture.deploy(unbound);
        }
        _ => fixture.deploy(deployment.clone()),
    }
    let key = agent_key!("ToolStreamingCaller", "rejected-schedule");
    let owner = fixture
        .executor
        .start_agent_with(&fixture.caller.id, key.clone(), HashMap::new(), Vec::new())
        .await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(60);
    let command = if matches!(rejection, Rejection::InvalidCommand) {
        "missing-command"
    } else {
        "no-stream"
    };
    let invocation_key = IdempotencyKey::fresh();
    let result = fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &key,
            &invocation_key,
            "schedule_command",
            input(due, command),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(result, Err(rejection.error().into()));
    // Change discovery so only recorded preparation can reproduce the old outcome.
    match rejection {
        Rejection::NotRegistered | Rejection::NotBound => fixture.deploy(deployment),
        _ => fixture.undeploy(),
    }
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "replay_probe", data_value!())
        .await?;
    assert_eq!(
        fixture
            .executor
            .invoke_and_await_agent_with_key(
                &fixture.caller,
                &key,
                &invocation_key,
                "schedule_command",
                input(due, command)
            )
            .await?
            .into_typed::<Result<String, String>>()?,
        result
    );
    assert!(gate.accepted.lock().unwrap().is_empty());
    let history = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    let preparations = history.starts_of(PREPARE_FN);
    assert_eq!(preparations.len(), 1);
    let preparation = history.call(preparations[0].oplog_index);
    assert_eq!(preparation.terminal_count(), 1);
    assert!(preparation.deliveries.is_empty());
    assert!(preparation.discards.is_empty());
    let prepared = preparation.end_response::<HostResponseGolemToolStartPreparation>()?;
    match rejection {
        Rejection::NotRegistered => assert!(matches!(
            prepared.result,
            Err(SerializableToolRpcError::NotFound { .. })
        )),
        Rejection::NotBound => assert!(matches!(
            prepared.result,
            Err(SerializableToolRpcError::Denied { .. })
        )),
        _ => assert!(prepared.result.is_ok()),
    }
    let schedules = history.starts_of(SCHEDULE_FN);
    assert_eq!(schedules.len(), 1);
    let call = history.call(schedules[0].oplog_index);
    assert_eq!(call.terminal_count(), 1);
    assert!(
        rejection.matches(
            &call
                .end_response::<HostResponseGolemToolInvocationAccepted>()?
                .result
                .unwrap_err()
        )
    );
    assert_eq!(call.deliveries.len(), 1);
    assert!(call.discards.is_empty());
    assert!(preparation.ends[0].oplog_index < schedules[0].oplog_index);
    assert!(call.ends[0].oplog_index < call.deliveries[0].oplog_index);
    assert!(!history.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(pending) if matches!(&pending.invocation, PublicAgentInvocation::ExternalTool(_)))));
    spin_until(
        SETTLE_TIMEOUT,
        "rejected schedule settled history",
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
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn unregistered_tool_schedule_delivers_typed_rejection_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rejected_schedule(
        last_unique_id,
        deps,
        provider,
        caller,
        Rejection::NotRegistered,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn unbound_tool_schedule_delivers_typed_rejection_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rejected_schedule(last_unique_id, deps, provider, caller, Rejection::NotBound).await
}

#[test]
#[timeout("3m")]
async fn invalid_command_tool_schedule_delivers_typed_rejection_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rejected_schedule(
        last_unique_id,
        deps,
        provider,
        caller,
        Rejection::InvalidCommand,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn denied_argument_tool_schedule_delivers_typed_rejection_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rejected_schedule(
        last_unique_id,
        deps,
        provider,
        caller,
        Rejection::DeniedArgument,
    )
    .await
}

#[derive(Clone, Copy)]
enum TargetOutcome {
    Cancelled,
    Completed,
}

async fn repair_schedule_after_target_outcome(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    outcome: TargetOutcome,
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
    let gate = Arc::new(ScheduleGate::default());
    gate.hold.store(true, Ordering::SeqCst);
    let mut overrides = fixture.overrides.clone();
    overrides.wrap_rpc = Some(gate.clone().wrap_rpc());
    let executor = executor.restart_with(Teardown::Drop, overrides).await?;
    let due = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(15);
    let call = fixture
        .call(
            &executor,
            &IdempotencyKey::fresh().value,
            &format!(
                "schedule-native-order:{}:{}",
                due.as_second(),
                due.subsec_nanosecond()
            ),
        )
        .await?;
    let invoking = tokio::spawn({
        let executor = executor.clone();
        let request = call.request.clone();
        async move { executor.invoke_agent_session(request).await }
    });
    within(
        SETTLE_TIMEOUT,
        "scheduled target acceptance before caller End",
        gate.arrived.notified(),
    )
    .await?;
    let accepted = gate.accepted.lock().unwrap()[0].1.clone();
    let child: InvocationId = accepted.idempotency_key.unwrap().into();
    let target = OwnedAgentId::new(
        fixture.context.default_environment_id,
        &golem_common::model::AgentId::standalone_tool_invocation(
            fixture.context.default_environment_id,
            type_id,
            child,
        ),
    );
    assert_ne!(target, call.owned, "the target can progress independently");
    assert_pending(
        &executor.get_oplog(&target, OplogIndex::INITIAL).await?,
        child,
        due,
    );
    match outcome {
        TargetOutcome::Cancelled => {
            let starter: Caller = gate.accepted.lock().unwrap()[0]
                .0
                .caller
                .clone()
                .expect("the child admission records its starter")
                .try_into()
                .map_err(anyhow::Error::msg)?;
            assert!(
                executor
                    .as_requester(starter)
                    .cancel_invocation(&target, &child)
                    .await?
            );
            assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
        }
        TargetOutcome::Completed => {
            fixture.release_wakes.cancel();
            assert_executed_once(&executor, &target, child, due, &fixture.effects).await?;
        }
    }
    let before = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let schedules = before.starts_of(SCHEDULE_FN);
    assert_eq!(schedules.len(), 1);
    assert!(before.call(schedules[0].oplog_index).ends.is_empty());
    let target_before = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let executor = executor.abort_and_restart(invoking, Teardown::Drop).await?;
    let result = within(
        CALL_TIMEOUT,
        "repair of schedule whose target already has an outcome",
        call.result(&executor),
    )
    .await??;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("expected standalone caller result");
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("schedule repair failed: {result:?}");
    };
    let expected = OwnedInvocationId::new(InvocationOwner::Tool(tool), child);
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String(expected.to_string()),
        "repair returns the original accepted invocation ID"
    );
    if matches!(outcome, TargetOutcome::Cancelled) {
        let wait = due - jiff::Timestamp::now();
        if wait.is_positive() {
            tokio::time::sleep(
                Duration::from_nanos(wait.as_nanos() as u64) + Duration::from_secs(1),
            )
            .await;
        }
    }
    let target_after = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let pending_count = |history: &[PublicOplogEntryWithIndex]| {
        history.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::PendingAgentInvocation(pending)
                if matches!(&pending.invocation, PublicAgentInvocation::ExternalTool(tool) if tool.invocation_id == child)
        )).count()
    };
    assert_eq!(pending_count(&target_before), 1);
    assert_eq!(
        pending_count(&target_after),
        1,
        "same-key repair must not append another invocation"
    );
    match outcome {
        TargetOutcome::Cancelled => {
            assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
            assert!(target_after.invocation(&child).started.is_empty());
            assert!(target_after.invocation(&child).terminals.is_empty());
            for history in [&target_before, &target_after] {
                assert_eq!(
                    history
                        .iter()
                        .filter(|entry| matches!(
                            &entry.entry,
                            PublicOplogEntry::CancelPendingInvocation(_)
                        ))
                        .count(),
                    1
                );
            }
        }
        TargetOutcome::Completed => {
            assert_executed_once(&executor, &target, child, due, &fixture.effects).await?;
            assert_eq!(fixture.effect_gate.attempts.load(Ordering::SeqCst), 1);
        }
    }
    {
        let accepted = gate.accepted.lock().unwrap();
        assert_eq!(
            accepted.len(),
            2,
            "one admission and one incomplete-call repair"
        );
        assert_eq!(gate.attempts.load(Ordering::SeqCst), 2);
        assert_eq!(accepted[0].0.request_key, accepted[1].0.request_key);
        assert_eq!(accepted[0].0.external_tool, accepted[1].0.external_tool);
        assert_eq!(accepted[0].0.schedule_at, accepted[1].0.schedule_at);
        assert_eq!(accepted[0].1.idempotency_key, accepted[1].1.idempotency_key);
    }
    let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    let schedules = history.starts_of(SCHEDULE_FN);
    assert_eq!(schedules.len(), 1);
    let repaired = history.call(schedules[0].oplog_index);
    assert_eq!(repaired.terminal_count(), 1);
    assert_eq!(repaired.deliveries.len(), 1);
    assert_eq!(
        repaired
            .end_response::<HostResponseGolemToolInvocationAccepted>()?
            .result,
        Ok(expected)
    );
    OplogShape::of(&history)
        .invocations(&[call.invocation_id])
        .assert_settled();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn incomplete_tool_schedule_repairs_acceptance_after_target_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    repair_schedule_after_target_outcome(
        last_unique_id,
        deps,
        provider,
        caller,
        TargetOutcome::Cancelled,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn incomplete_tool_schedule_repairs_acceptance_after_target_completion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    repair_schedule_after_target_outcome(
        last_unique_id,
        deps,
        provider,
        caller,
        TargetOutcome::Completed,
    )
    .await
}

async fn invalid_schedule_time(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    seconds: i64,
    nanoseconds: u32,
) -> anyhow::Result<()> {
    let gate = Arc::new(ScheduleGate::default());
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
    fixture.deploy(deployment);
    let key = agent_key!("ToolStreamingCaller", "invalid-schedule-time");
    let owner = fixture
        .executor
        .start_agent_with(&fixture.caller.id, key.clone(), HashMap::new(), Vec::new())
        .await?;
    let invocation_key = IdempotencyKey::fresh();
    let value = data_value!(seconds, nanoseconds, "no-stream", "native-order");
    let result = fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &key,
            &invocation_key,
            "schedule_command",
            value.clone(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(result, Err("protocol-error".into()));
    assert_eq!(gate.attempts.load(Ordering::SeqCst), 0);
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "replay_probe", data_value!())
        .await?;
    let replayed = fixture
        .executor
        .invoke_and_await_agent_with_key(
            &fixture.caller,
            &key,
            &invocation_key,
            "schedule_command",
            value,
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(replayed, result);
    assert_eq!(
        gate.attempts.load(Ordering::SeqCst),
        0,
        "invalid time must never reach target admission, including during replay"
    );
    let history = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    let schedules = history.starts_of(SCHEDULE_FN);
    assert_eq!(schedules.len(), 1);
    let call = history.call(schedules[0].oplog_index);
    assert_eq!(call.terminal_count(), 1);
    assert!(matches!(
        call.end_response::<HostResponseGolemToolInvocationAccepted>()?
            .result,
        Err(SerializableRpcError::ProtocolError { .. })
    ));
    assert_eq!(
        call.deliveries.len(),
        1,
        "the final schedule completion delivers the typed error"
    );
    assert!(call.discards.is_empty());
    assert!(call.ends[0].oplog_index < call.deliveries[0].oplog_index);
    let finished = history.iter().find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(finished) if finished.method_name.as_deref() == Some("schedule_command"))).expect("the invalid schedule returns a typed result");
    assert!(call.deliveries[0].oplog_index < finished.oplog_index);
    let PublicOplogEntry::Start(start) = &schedules[0].entry else {
        unreachable!()
    };
    let request = HostRequestGolemToolSchedule::from_value(start.request.as_ref().unwrap().value())
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(request.scheduled_time.seconds, seconds);
    assert_eq!(request.scheduled_time.nanoseconds, nanoseconds);
    assert!(!history.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(pending) if matches!(&pending.invocation, PublicAgentInvocation::ExternalTool(_)))));
    spin_until(
        SETTLE_TIMEOUT,
        "invalid schedule settled history",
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
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn tool_schedule_rejects_invalid_nanoseconds_through_durable_completion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    invalid_schedule_time(
        last_unique_id,
        deps,
        provider,
        caller,
        jiff::Timestamp::now().as_second(),
        1_000_000_000,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn tool_schedule_rejects_out_of_range_seconds_through_durable_completion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    invalid_schedule_time(last_unique_id, deps, provider, caller, i64::MAX, 0).await
}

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

//! Standalone tool owners, the guest invocation ID of a tool, and ephemeral external tool owners.

use super::*;
use test_r::{test, timeout};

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
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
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
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let BaselineToolDeployment {
        component,
        mut deployment,
        ..
    } = BaselineToolDeployment::store(&executor, deps, &context, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let type_id = deployment.registered_tools[&tool].type_id;
    // This scenario compares standalone and hosted identities on the same component.
    let agent_owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName("ToolStreamingCaller".into()),
    };
    let mut hosted_bindings = deployment.tool_bindings[&ToolBindingOwner::ComponentBaseline {
        component_id: component.id,
    }]
        .clone();
    for binding in hosted_bindings.values_mut() {
        binding.owner = agent_owner.clone();
    }
    deployment
        .tool_bindings
        .insert(agent_owner, hosted_bindings);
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
    for standalone in [true, false] {
        let key = IdempotencyKey::fresh();
        let request_key =
            InvocationRequestKey::external(executor.auth_ctx().idempotency_scope(), Some(&key));
        let call = executor.standalone_tool(
            &component,
            type_id,
            "streaming",
            "invocation-id",
            &key,
            InvocationIdInput {
                rpc_name: standalone.then(|| "standalone-guest-id".into()),
            }
            .into_typed_schema_value()?,
        )?;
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
    let call = fixture.call(&executor, &IdempotencyKey::fresh().value, "native-order")?;
    let owned = call.owned.clone();
    let request = call.request.clone();

    // Concurrent same-key callers, reverse result observation → one Started and one effect.
    effect_gate.hold_next.store(true, Ordering::SeqCst);
    let (first_session, second_session) =
        tokio::join!(call.attach(&executor), call.attach(&executor));
    let sessions = [first_session?, second_session?];
    tokio::time::timeout(CHECKPOINT_TIMEOUT, effect_gate.arrived.notified()).await?;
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
    let metadata = executor.get_worker_metadata(&owned).await?;
    assert_eq!(metadata.owner_kind, OwnerKind::StandaloneTool);
    let before = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
    assert!(
        matches!(&before[0].entry, PublicOplogEntry::Create(parameters) if parameters.agent_mode == AgentMode::Durable)
    );
    // Same key, other component → idempotency-key-conflict, first oplog unchanged.
    let mut conflict = request.clone();
    conflict.component_id = Some(provider_component.id.into());
    let error = executor.invoke_agent_session(conflict).await.unwrap_err();
    assert_eq!(
        error
            .invocation_error()
            .expect("typed rejection")
            .rejection_reason(),
        Some(InvocationRejectionReason::IdempotencyConflict)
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
    assert_eq!(
        before,
        executor.get_oplog(&owned, OplogIndex::INITIAL).await?
    );
    drop(executor);
    verify_completed_standalone_after_restart(deps, &fixture, &call, first).await
}

async fn verify_completed_standalone_after_restart(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    call: &StandaloneToolCall,
    first: InvocationSessionResult,
) -> anyhow::Result<()> {
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
    let owned = &call.owned;
    let effects = &fixture.effects;
    let effect_gate = &fixture.effect_gate;
    // Completed replay after executor restart → same result, one Started/Finished and no new effect.
    assert_eq!(first, call.result(&executor).await?);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(effect_gate.attempts.load(Ordering::SeqCst), 1);
    let oplog = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count(),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
    );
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
    let scheduled_request = |label: &str| -> anyhow::Result<StandaloneToolCall> {
        let mut call = fixture.call(&executor, label, "native-order")?;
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
    } = scheduled_request("scheduled-survives-restart")?;
    let due_after_restart = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10);
    scheduled.schedule_at = Some(prost_types::Timestamp {
        seconds: due_after_restart.as_second(),
        nanos: due_after_restart.subsec_nanosecond(),
    });
    let StandaloneToolCall {
        owned: pending_owner,
        invocation_id: pending_id,
        request: pending,
    } = scheduled_request("cancelled-due-pending")?;
    let StandaloneToolCall {
        owned: cancelled_owner,
        invocation_id: cancelled_id,
        request: mut cancelled,
    } = scheduled_request("cancelled-across-restart")?;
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
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingAgentInvocation(_)))
                .count(),
            1
        );
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        );
    }
    // Schedule pending entry; restart before due → no execution before the deadline.
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    fixture.environment.set_tool_deployment(
        fixture.context.default_environment_id,
        fixture.tools.component.id,
        fixture.tools.component.revision,
        None,
    );
    drop(executor);
    verify_scheduled_and_cancelled_after_restart(
        deps,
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

async fn verify_scheduled_and_cancelled_after_restart(
    deps: &WorkerExecutorTestDependencies,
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
    let context = &fixture.context;
    let overrides = &fixture.overrides;
    let effects = &fixture.effects;
    let executor = start_with_overrides(deps, context, overrides.clone()).await?;
    assert!(
        jiff::Timestamp::now() < due_after_restart,
        "restart must precede the scheduled deadline"
    );
    assert!(
        executor
            .cancel_invocation(&pending_owner, &pending_id)
            .await?
    );
    assert!(
        executor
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
        assert_eq!(
            summary.state,
            golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState::Cancelled
                as i32
        );
    }
    let pending_oplog = executor
        .get_oplog(&pending_owner, OplogIndex::INITIAL)
        .await?;
    assert!(
        !pending_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert_eq!(
        pending_oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::CancelPendingInvocation(_)))
            .count(),
        1
    );
    let cancelled_oplog = executor
        .get_oplog(&cancelled_owner, OplogIndex::INITIAL)
        .await?;
    assert!(
        !cancelled_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert_eq!(
        cancelled_oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::CancelPendingInvocation(_)))
            .count(),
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
    // Both deployment and canonical-command validation precede the durable Create pin.
    let StandaloneToolCall {
        owned: unaccepted_owner,
        request: mut unaccepted,
        ..
    } = fixture.call(&executor, "standalone-unaccepted", "standalone-unaccepted")?;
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
            Some(InvocationError::Rejected { worker_error: Some(WorkerExecutorError::InvalidRequest { details }), .. })
                if details == "external tool deployment revision does not match"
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
    *discovery.first_deployment.write().unwrap() = Some(Arc::new(fixture.tools.deployment.clone()));
    discovery.release_first_call();
    let call = fixture.call(&executor, "create-before-pending", "native-order")?;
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
            Some(InvocationError::Rejected { worker_error: Some(WorkerExecutorError::InvalidRequest { details }), .. })
                if details == "external tool deployment revision does not match"
        ),
        "{error:#}"
    );
    assert_eq!(
        executor.stored_oplog(&call.owned.agent_id).await,
        before,
        "a revision mismatch must leave only the winning Create"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    assert_eq!(discovery.activation_calls(), 1);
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
        1,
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
    let fresh = fixture.call(&executor, "no-pin-during-discovery-outage", "native-order")?;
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
    let call = fixture.call(&executor, "revision-precedence", "native-order")?;
    fixture.effect_gate.hold_next.store(true, Ordering::SeqCst);
    let original = call.attach(&executor).await?;
    tokio::time::timeout(CHECKPOINT_TIMEOUT, fixture.effect_gate.arrived.notified()).await?;
    let mut retry = call.request.clone();
    retry
        .external_tool
        .as_mut()
        .unwrap()
        .expected_deployment_revision = Some(999);
    let mut retried_call = fixture.call(&executor, "revision-precedence", "native-order")?;
    retried_call.request = retry.clone();
    let follower = retried_call.attach(&executor).await?;
    fixture.effect_gate.release.notify_one();
    let result = original.result().await?;
    assert_eq!(follower.result().await?, result);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);

    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    let executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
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
        let call = fixture.call(&executor, value, value)?;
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
        drop(executor);
        drop(checkpoint);
        executor = start_with_overrides(deps, context, overrides.clone()).await?;
        replay_effect_checkpoint(&mut fixture.checkpoints, &executor, &call, value).await?;
        // Before/after recorded effect → recovery adds only the missing effect, never a duplicate.
        assert_eq!(fixture.effects.load(Ordering::SeqCst), after_recovery);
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
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
                .count(),
            1
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .count(),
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
    let call = fixture.call(&executor, "standalone-promise", "standalone-promise")?;
    let promise = suspend_standalone_at_promise(&mut fixture, &executor, &call).await?;
    drop(executor);
    executor = start_with_overrides(deps, &fixture.context, fixture.overrides.clone()).await?;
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
    let call = fixture.call(
        &executor,
        "standalone-held-effect",
        "standalone-held-effect",
    )?;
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
    tokio::time::timeout(CHECKPOINT_TIMEOUT, effect_gate.arrived.notified()).await?;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let attempts_before_crash = effect_gate.attempts.load(Ordering::SeqCst);
    let before_response = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
    assert!(before_response.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "http::client::send")
            && !before_response.iter().any(|terminal| matches!(&terminal.entry, PublicOplogEntry::End(end) if end.start_index == entry.oplog_index))
    }), "effect happened while its HTTP Start still had no End");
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
        recovered
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .count(),
        1
    );
    assert!(incomplete_starts_before(&recovered, OplogIndex::from_u64(u64::MAX)).is_empty());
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
    timer_crash: InvocationStart,
}

async fn commit_terminal_before_retention_timer_insert(
    fixture: &mut StandaloneFixture,
    executor: &TestWorkerExecutor,
) -> anyhow::Result<RetentionOwners> {
    let original = fixture.call(executor, "standalone-retained", "native-order")?;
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
    } = fixture.call(executor, "retention-suspended", "standalone-promise")?;
    suspended.mode = ProtoInvocationMode::Schedule as i32;
    executor.invoke_agent_session(suspended).await?;
    let suspended_promise = fixture.promises.reach("standalone-promise").await?;
    wait_for_promise_checkpoint_to_await(executor, &suspended_owner.agent_id, &suspended_promise)
        .await?;
    let StandaloneToolCall {
        owned: timer_crash_owner,
        request: timer_crash,
        ..
    } = fixture.call(
        executor,
        "standalone-retention-crash",
        "standalone-retention-crash",
    )?;
    retention_insert.hold_next.store(true, Ordering::SeqCst);
    let mut trigger = timer_crash.clone();
    trigger.mode = ProtoInvocationMode::Schedule as i32;
    executor.invoke_agent_session(trigger).await?;
    tokio::time::timeout(CHECKPOINT_TIMEOUT, retention_insert.arrived.notified()).await?;
    // Terminal persisted, timer insertion lost → cold load must repair deletion.
    assert!(
        executor
            .stored_oplog(&timer_crash_owner.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
    );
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
                last_oplog_index: ARCHIVE_LAST_INDEX,
                next_after: Duration::from_secs(1),
            })
            .map_err(anyhow::Error::msg)?,
        )
        .await?;
    tokio::time::timeout(CHECKPOINT_TIMEOUT, async {
        while storage.get_action(&archive_id).await.unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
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
    expired_replacement.wrap_scheduler_storage = Some(Arc::new({
        let release = release_replacement_deletion.clone();
        move |inner| {
            Arc::new(PausedScheduler {
                inner,
                release: release.clone(),
                invocation_wake: Default::default(),
                acknowledged: Default::default(),
            })
        }
    }));
    let executor = start_with_overrides(deps, context, expired_replacement).await?;
    let mut replacement_request = request.clone();
    replacement_request.external_tool.as_mut().unwrap().input = fixture
        .call(&executor, "retention-replacement", "retention-replacement")?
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
    tokio::time::timeout(CHECKPOINT_TIMEOUT, async {
        while storage.count_due(now, &assignment).await.unwrap() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stale retention action was not acknowledged");
    assert_eq!(
        executor.get_worker_metadata(owned).await?.fingerprint,
        replacement.fingerprint
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn standalone_tool_retains_startup_failure_and_reschedules_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let context = &fixture.context;
    let component = &fixture.tools.component;
    let deployment = fixture.tools.deployment.clone();
    let environment_state = &fixture.environment;
    let overrides = &fixture.overrides;
    let retention_insert = &fixture.retention_insert;
    let storage = fixture.storage.lock().unwrap().clone().unwrap();
    let failed_component = executor
        .component_dep(&context.default_environment_id, caller)
        .name("virtual-native-policy-failed")
        .store()
        .await?;
    let mut failed_deployment = deployment;
    let baseline = ToolBindingOwner::ComponentBaseline {
        component_id: component.id,
    };
    let mut bindings = failed_deployment.tool_bindings.remove(&baseline).unwrap();
    let failed_baseline = ToolBindingOwner::ComponentBaseline {
        component_id: failed_component.id,
    };
    for binding in bindings.values_mut() {
        binding.owner = failed_baseline.clone();
    }
    failed_deployment
        .tool_bindings
        .insert(failed_baseline, bindings);
    environment_state.set_tool_deployment(
        context.default_environment_id,
        failed_component.id,
        failed_component.revision,
        Some(failed_deployment),
    );
    let StandaloneToolCall {
        owned: failed_owner,
        invocation_id: failed_id,
        request: mut failed_start,
    } = fixture.call(
        &executor,
        "standalone-startup-failure",
        "standalone-startup-failure",
    )?;
    failed_start.component_id = Some(failed_component.id.into());
    failed_start.mode = ProtoInvocationMode::Schedule as i32;
    drop(executor);
    let hold_deletion = CancellationToken::new();
    let mut short_retention = overrides.clone();
    short_retention.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = INITIAL_FAILURE_RETENTION;
    }));
    short_retention.wrap_scheduler_storage = Some(Arc::new({
        let release = hold_deletion.clone();
        let gate = retention_insert.clone();
        move |inner| {
            Arc::new(PausedScheduler {
                inner: Arc::new(retention_storage::HoldRetentionInsert {
                    inner,
                    gate: gate.clone(),
                }),
                release: release.clone(),
                invocation_wake: Default::default(),
                acknowledged: Default::default(),
            })
        }
    }));
    let executor = start_with_overrides(deps, context, short_retention.clone()).await?;
    executor.invoke_agent_session(failed_start.clone()).await?;
    executor
        .wait_for_status(&failed_owner, AgentStatus::Failed, CHECKPOINT_TIMEOUT)
        .await?;
    let failed_history = executor.stored_oplog(&failed_owner.agent_id).await;
    // Primary instantiation refused → retained Error, no invocation Started, deletion timer present.
    assert!(
        failed_history
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Error { .. }))
    );
    let failed_oplog = executor
        .get_oplog(&failed_owner, OplogIndex::INITIAL)
        .await?;
    assert!(
        !failed_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert!(
        storage
            .get_action(&ScheduleId::for_finished_invocation(&failed_owner))
            .await?
            .is_some()
    );
    let failed_summary = executor
        .get_invocation(
            &failed_owner.agent_id,
            failed_owner.environment_id,
            failed_id,
        )
        .await?
        .expect("the failed standalone invocation must remain readable")
        .expect("the accepted invocation must have a summary");
    assert_eq!(
        failed_summary.state,
        InvocationLifecycleState::Failed as i32
    );
    drop(executor);
    verify_retained_startup_failure_after_restart(
        deps,
        &fixture,
        short_retention,
        RetainedStartupFailure {
            owner: failed_owner,
            request: failed_start,
            history: failed_history,
            invocation_id: failed_id,
            summary: failed_summary,
        },
        hold_deletion,
    )
    .await
}

struct RetainedStartupFailure {
    owner: OwnedAgentId,
    request: InvocationStart,
    history: Vec<OplogEntry>,
    invocation_id: InvocationId,
    summary: InvocationSummary,
}

async fn verify_retained_startup_failure_after_restart(
    deps: &WorkerExecutorTestDependencies,
    fixture: &StandaloneFixture,
    mut short_retention: TestExecutorOverrides,
    failure: RetainedStartupFailure,
    hold_deletion: CancellationToken,
) -> anyhow::Result<()> {
    let RetainedStartupFailure {
        owner: failed_owner,
        request: mut failed_start,
        history: failed_history,
        invocation_id: failed_id,
        summary: failed_summary,
    } = failure;
    let context = &fixture.context;
    let retention_insert = &fixture.retention_insert;
    short_retention.configure = Some(Arc::new(|config| {
        config.standalone_tool_invocation_retention = EXTENDED_FAILURE_RETENTION;
    }));
    let executor = start_with_overrides(deps, context, short_retention).await?;
    assert_eq!(
        executor.get_worker_metadata(&failed_owner).await?.status,
        AgentStatus::Failed
    );
    assert_eq!(
        executor.stored_oplog(&failed_owner.agent_id).await,
        failed_history
    );
    assert_eq!(
        executor
            .get_invocation(
                &failed_owner.agent_id,
                failed_owner.environment_id,
                failed_id
            )
            .await?
            .expect("a restart must not hide the failed invocation"),
        Some(failed_summary),
        "the public summary must retain its terminal failure after restart"
    );
    // Same-key lookup after restart → same typed failure, unchanged retained history.
    failed_start.mode = ProtoInvocationMode::Await as i32;
    let failure = tokio::time::timeout(
        FAILURE_LOOKUP_TIMEOUT,
        executor.invoke_agent_session(failed_start),
    )
    .await
    .expect("a retained primary startup failure must answer a same-key caller");
    let failure = failure.expect_err("a terminal startup failure became a success");
    assert!(
        matches!(
            failure.invocation_error(),
            Some(InvocationError::Failed { .. })
        ),
        "the same-key caller gets the failure outcome, not a rejection: {failure:#}"
    );
    let Some(WorkerExecutorError::FailedToResumeAgent { reason, .. }) = failure.worker_error()
    else {
        anyhow::bail!("expected FailedToResumeAgent: {failure:#}");
    };
    assert!(
        matches!(reason.as_ref(), WorkerExecutorError::Runtime { details } if details == "primary instantiation refused"),
        "{failure:#}"
    );
    assert_eq!(
        executor.stored_oplog(&failed_owner.agent_id).await,
        failed_history,
        "reading the retained failure must not execute the owner again"
    );
    // Old retention deadline → rescheduled deletion, not premature removal.
    hold_deletion.cancel();
    tokio::time::timeout(CHECKPOINT_TIMEOUT, retention_insert.rescheduled.notified()).await?;
    assert_eq!(
        executor.get_worker_metadata(&failed_owner).await?.status,
        AgentStatus::Failed
    );
    wait_for_retention_deletion(&executor, &failed_owner)
        .await
        .expect("terminal startup failure was not deleted by retention after restart");
    assert!(
        executor
            .stored_oplog(&failed_owner.agent_id)
            .await
            .is_empty()
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn ephemeral_external_tool_owner_converges_and_uses_component_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let NativeOrderHttpServer {
        port: http_port,
        server: _server,
        effects,
    } = start_native_order_http_server(None).await;
    let owner_loads = Arc::new(AtomicUsize::new(0));
    let loads = owner_loads.clone();
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting =
                golem_worker_executor::services::golem_config::SnapshotPolicy::EveryNInvocation {
                    count: 1,
                };
        })),
        environment_state_service: Some(environment_state.clone()),
        wrap_component_service: Some(Arc::new(move |inner| {
            Arc::new(BaselineOwnerComponentService {
                inner,
                owner_loads: loads.clone(),
                http_port,
                extra_env: Default::default(),
                plugins: Default::default(),
            })
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .name("virtual-native-policy")
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    let agent_owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName("ToolStreamingCaller".to_string()),
    };
    let mut bindings = deployment
        .tool_bindings
        .remove(&agent_owner)
        .expect("caller bindings");
    let baseline_owner = ToolBindingOwner::ComponentBaseline {
        component_id: caller_component.id,
    };
    for binding in bindings.values_mut() {
        binding.owner = baseline_owner.clone();
    }
    bindings
        .get_mut(&ToolName::try_from("streaming").unwrap())
        .unwrap()
        .filesystem_access = ToolFilesystemAccess::Allowed;
    deployment.tool_bindings.insert(baseline_owner, bindings);
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let caller = callers::account(context.account_id);
    let key = IdempotencyKey::fresh();
    let invocation_context = InvocationContextStack::fresh();
    let (first, second) = tokio::join!(
        executor.get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &key,
            &invocation_context,
            caller.clone(),
        ),
        executor.get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &key,
            &invocation_context,
            caller.clone(),
        )
    );
    let first = first?;
    let second = second?;
    assert!(Arc::ptr_eq(&first, &second));
    let owner_id = first.agent_id();
    let owner_owned = OwnedAgentId::new(context.default_environment_id, &owner_id);
    assert_eq!(
        owner_id,
        golem_common::model::AgentId::external_tool_owner(
            context.default_environment_id,
            caller_component.id,
            &key
        )
    );
    let owner_metadata = first.get_latest_worker_metadata().await;
    assert_eq!(owner_metadata.owner_kind, OwnerKind::EphemeralExternalTool);
    assert_eq!(owner_metadata.agent_mode, AgentMode::Ephemeral);
    assert!(owner_metadata.last_known_status.total_linear_memory_size > 0);
    assert_eq!(
        owner_metadata.fingerprint,
        second.get_latest_worker_metadata().await.fingerprint
    );

    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "value".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String("native-order".to_string())],
        },
    );
    let invoke = || {
        executor.invoke_external_tool(
            &owner_id,
            owner_metadata.fingerprint,
            key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
    };
    let mut initializer = first
        .owner_execution()
        .test_gate_next_monotonic_clock_start();
    let check_initialization = async {
        initializer.entered().await;
        let oplog = executor
            .get_oplog(&owner_owned, OplogIndex::INITIAL)
            .await?;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingAgentInvocation(_)))
                .count(),
            1
        );
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        );
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        initializer.release();
        Ok::<_, golem_service_base::error::worker_executor::WorkerExecutorError>(())
    };
    let (output, retry, ()) = tokio::try_join!(invoke(), invoke(), check_initialization)?;
    assert_eq!(output, retry);
    let AgentInvocationResult::ExternalTool { result: Ok(result) } = output.result else {
        anyhow::bail!("expected successful baseline external tool result, got {output:?}");
    };
    let Some(SchemaValue::String(value)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected baseline external tool string result");
    };
    assert_eq!(value, "no-stream:native-order");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 1);
    assert!(
        first.memory_requirement().await?
            >= owner_metadata.last_known_status.total_linear_memory_size
    );
    assert_eq!(
        first.resident_component_charge_requirement().await,
        (
            caller_component.id,
            caller_component.revision,
            owner_metadata.last_known_status.component_size
        ),
    );
    let oplog = executor
        .get_oplog(&owner_owned, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().take_while(|entry| !matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .any(|entry| matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name == "monotonic_clock::now")),
        "the real component's core initializer must run before tool dispatch");
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .count(),
        1
    );

    let interrupted_key = IdempotencyKey::fresh();
    let interrupted = executor
        .get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &interrupted_key,
            &InvocationContextStack::fresh(),
            caller.clone(),
        )
        .await?;
    let interrupted_id = interrupted.agent_id();
    let interrupted_owned = OwnedAgentId::new(context.default_environment_id, &interrupted_id);
    let interrupted_fingerprint = interrupted.get_latest_worker_metadata().await.fingerprint;
    let mut interrupted_gate = executor.gate_next_entity_body_start(&interrupted_id);
    let interrupted_call = || {
        executor.invoke_external_tool(
            &interrupted_id,
            interrupted_fingerprint,
            interrupted_key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
    };
    let crash = async {
        interrupted_gate.entered().await;
        executor.simulated_crash(&interrupted_owned).await
    };
    let (interrupted_result, crash_result) =
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(interrupted_call(), crash)
        })
        .await
        .expect("losing an external owner's Store must terminate its accepted invocation");
    crash_result?;
    interrupted_result.expect_err("ephemeral execution cannot restart after losing its Store");
    interrupted_call()
        .await
        .expect_err("same-key retry must not restart the lost external owner");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 2);
    executor.delete_worker(&interrupted_owned).await?;
    drop(interrupted_gate);
    drop(interrupted);

    let startup_key = IdempotencyKey::fresh();
    let startup = executor
        .get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &startup_key,
            &InvocationContextStack::fresh(),
            caller.clone(),
        )
        .await?;
    let startup_id = startup.agent_id();
    let startup_owned = OwnedAgentId::new(context.default_environment_id, &startup_id);
    let startup_fingerprint = startup.get_latest_worker_metadata().await.fingerprint;
    let mut initializer = startup
        .owner_execution()
        .test_gate_next_monotonic_clock_start();
    let startup_call = || {
        executor.invoke_external_tool(
            &startup_id,
            startup_fingerprint,
            startup_key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
    };
    let interrupt_initialization = async {
        initializer.entered().await;
        initializer.abort_as_restart();
    };
    let (startup_result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(startup_call(), interrupt_initialization)
    })
    .await
    .expect("interrupted core initialization must terminate the accepted tool call");
    startup_result.expect_err("core initialization must not restart an external owner");
    startup_call().await.expect_err(
        "same-key retry must not recreate the component after interrupted initialization",
    );
    assert_eq!(owner_loads.load(Ordering::SeqCst), 3);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let startup_oplog = executor
        .get_oplog(&startup_owned, OplogIndex::INITIAL)
        .await?;
    assert!(
        !startup_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
    );
    assert!(
        startup_oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_)))
    );
    executor.delete_worker(&startup_owned).await?;
    drop(startup);

    let fresh_key = IdempotencyKey::fresh();
    let fresh = executor
        .get_or_add_ephemeral_external_tool(
            caller_component.id,
            context.default_environment_id,
            &fresh_key,
            &InvocationContextStack::fresh(),
            caller.clone(),
        )
        .await?;
    assert_ne!(fresh.agent_id(), owner_id);

    // Agent exports exist, but an external owner must not construct or update any agent type.
    first
        .enqueue_manual_update(
            caller_component.revision,
            golem_common::model::caller::Caller::anonymous(),
        )
        .await
        .expect_err("virtual owners cannot update a primary guest");
    first
        .clone()
        .invoke(golem_common::model::AgentInvocation::ManualUpdate {
            target_revision: caller_component.revision,
            requester: golem_common::model::caller::Caller::anonymous(),
        })
        .await
        .err()
        .expect("regular ingress cannot execute a primary guest on a virtual owner");

    let lost_id = fresh.agent_id();
    let lost_owned = OwnedAgentId::new(context.default_environment_id, &lost_id);
    let lost_fingerprint = fresh.get_latest_worker_metadata().await.fingerprint;
    let mut body_gate = executor.gate_next_entity_body_start(&lost_id);
    {
        let pending = executor.invoke_external_tool(
            &lost_id,
            lost_fingerprint,
            fresh_key.clone(),
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        );
        tokio::pin!(pending);
        tokio::select! {
            () = body_gate.entered() => {},
            result = &mut pending => anyhow::bail!("invocation ended before body gate: {result:?}"),
        }
        let update_error = executor
            .auto_update_worker(&lost_owned, ComponentRevision::new(1000).unwrap(), false)
            .await
            .expect_err("automatic update must not interrupt a virtual owner's invocation");
        assert!(
            update_error.to_string().contains("NotAnAgent"),
            "unexpected update rejection: {update_error}"
        );
        assert!(
            fresh
                .get_latest_worker_metadata()
                .await
                .last_known_status
                .pending_updates
                .is_empty()
        );
        executor.commit_oplog(&lost_id).await?;
    }
    drop(first);
    drop(second);
    drop(fresh);
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let observed = executor
        .invoke_external_tool(
            &owner_id,
            owner_metadata.fingerprint,
            key,
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input.clone(),
            InvocationContextStack::fresh(),
            caller.clone(),
            None,
        )
        .await?;
    assert!(matches!(
        observed.result,
        AgentInvocationResult::ExternalTool { result: Ok(_) }
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 4);

    let failed = executor
        .invoke_external_tool(
            &lost_id,
            lost_fingerprint,
            fresh_key,
            ToolName::try_from("streaming").unwrap(),
            vec!["no-stream".to_string()],
            input,
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await
        .expect_err("accepted ephemeral execution must not restart after executor loss");
    assert!(failed.to_string().contains("ephemeral"), "{failed}");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(owner_loads.load(Ordering::SeqCst), 4);
    executor.delete_worker(&lost_owned).await?;
    executor.delete_worker(&owner_owned).await?;
    drop(body_gate);

    Ok(())
}

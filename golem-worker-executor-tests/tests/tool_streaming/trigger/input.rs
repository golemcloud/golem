// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::*;
use golem_common::model::Timestamp;
use golem_common::model::durable_stream::{
    AttachedStreamSegmentRequest, DurableStreamReadRequest, SessionStreamRole,
    StreamAttachmentControlOperation, StreamAttachmentControlRequest, StreamItemsRecord,
    StreamSessionRecord,
};
use golem_common::model::oplog::{OplogEntry, OplogPayload};
use golem_common::schema::FromSchema;
use golem_service_base::model::auth::AuthCtx;
use golem_worker_executor::services::rpc::DurableStreamRemoteError;
use golem_worker_executor_test_utils::{EmulatedWorkerService, WorkerServiceOptions};
use test_r::test;

#[derive(Default)]
struct InputCancellationGate {
    remote: std::sync::Mutex<Option<Arc<dyn Rpc>>>,
    accepted: std::sync::Mutex<Vec<InvocationAccepted>>,
    requests: std::sync::Mutex<Vec<StreamAttachmentControlRequest>>,
    generation: AtomicUsize,
    arrived: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl RpcDecorator for InputCancellationGate {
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
        let accepted = remote.admit_external_tool(request).await?;
        self.accepted.lock().unwrap().push(accepted.clone());
        Ok(accepted)
    }

    async fn control_durable_stream_attachment(
        &self,
        inner: &dyn Rpc,
        request: StreamAttachmentControlRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        if matches!(
            request.operation,
            StreamAttachmentControlOperation::Cancel { .. }
        ) {
            self.requests.lock().unwrap().push(request.clone());
            if self.generation.load(Ordering::SeqCst) == 1 {
                self.arrived.notify_one();
                std::future::pending::<()>().await;
            }
        }
        inner
            .control_durable_stream_attachment(request, auth_ctx)
            .await
    }
}

async fn standalone_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    mode: &str,
    before_intent: bool,
) -> anyhow::Result<()> {
    let StandaloneSetup {
        mut fixture,
        mut executor,
    } = StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let tool = ToolName::try_from("streaming").unwrap();
    let type_id = fixture.tools.deployment.registered_tools[&tool].type_id;
    fixture.environment.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        type_id,
    );
    let cleanup = Arc::new(InputCancellationGate::default());
    if mode == "trigger-input-prefix" {
        let service = EmulatedWorkerService::start(
            WorkerServiceOptions::default().component_owner(fixture.context.account_id),
        )
        .await?;
        let shard = Arc::new(std::sync::Mutex::new(None));
        let mut overrides = fixture.overrides.clone().with_worker_service(&service);
        if before_intent {
            let configure = overrides.configure.clone();
            overrides.configure = Some(Arc::new(move |config| {
                if let Some(configure) = &configure {
                    configure(config);
                }
                config.oplog.max_operations_before_commit = u64::MAX;
            }));
        }
        overrides.wrap_shard_service = Some(Arc::new({
            let shard = shard.clone();
            move |inner| {
                *shard.lock().unwrap() = Some(inner.clone());
                inner
            }
        }));
        overrides.wrap_rpc = Some(Arc::new({
            let cleanup = cleanup.clone();
            let environment = fixture.environment.clone();
            move |inner| {
                cleanup.generation.fetch_add(1, Ordering::SeqCst);
                *cleanup.remote.lock().unwrap() = Some(Arc::new(
                    service.remote_rpc(
                        shard
                            .lock()
                            .unwrap()
                            .clone()
                            .expect("shard service initialized"),
                        environment.clone(),
                    ),
                ));
                Arc::new(golem_worker_executor_test_utils::DecoratedRpc::new(
                    cleanup.clone(),
                    inner,
                ))
            }
        }));
        executor = executor.restart_with(Teardown::Drop, overrides).await?;
    }
    let call = fixture
        .call(&executor, &IdempotencyKey::fresh().value, mode)
        .await?;
    let before_cutoff = if mode == "trigger-input-prefix" {
        use golem_common::model::durable_stream::StreamTerminalOrigin;
        fixture
            .effect_gate
            .hold_next
            .store(before_intent, Ordering::SeqCst);
        call.start(&executor).await?;
        let mut checkpoints = std::collections::HashMap::new();
        for _ in 0..2 {
            let arrival = within(
                SETTLE_TIMEOUT,
                "the stdin producer and starter checkpoints",
                fixture.promises.recv(),
            )
            .await?
            .expect("promise checkpoint server remains open");
            assert!(matches!(
                arrival.name.as_str(),
                "standalone-trigger-input-cutoff" | "standalone-trigger-input-producer"
            ));
            assert!(checkpoints.insert(arrival.name.clone(), arrival).is_none());
        }
        let checkpoint = checkpoints
            .remove("standalone-trigger-input-cutoff")
            .unwrap();
        let producer_checkpoint = checkpoints
            .remove("standalone-trigger-input-producer")
            .unwrap();
        wait_for_promise_checkpoint_to_await(&executor, &call.owned.agent_id, &checkpoint).await?;
        let intent_commit = if before_intent {
            within(
                SETTLE_TIMEOUT,
                "target stdin effect",
                fixture.effect_gate.arrived.notified(),
            )
            .await?;
            let accepted = cleanup.accepted.lock().unwrap()[0].clone();
            let target = OwnedAgentId::new(
                fixture.context.default_environment_id,
                &accepted
                    .agent_id
                    .unwrap()
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            );
            let mut gate = executor
                .gate_before_next_oplog_commit(&target.agent_id, |entry| {
                    let OplogEntry::StreamSession { record, .. } = entry else {
                        return false;
                    };
                    let record = match record {
                        OplogPayload::Inline(record) => Some(record.as_ref()),
                        OplogPayload::SerializedInline {
                            cached: Some(record),
                            ..
                        }
                        | OplogPayload::External {
                            cached: Some(record),
                            ..
                        } => Some(record.as_ref()),
                        _ => None,
                    };
                    matches!(record, Some(StreamSessionRecord::ConsumerCancelIntent(_)))
                })
                .await;
            fixture.effect_gate.release.notify_one();
            within(
                SETTLE_TIMEOUT,
                "first stdin cancellation intent commit",
                gate.entered(),
            )
            .await?;
            let history = executor.stored_oplog(&target.agent_id).await;
            let child: InvocationId = accepted.idempotency_key.unwrap().into();
            assert_eq!(history.iter().filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { invocation_id, .. } if *invocation_id == child)).count(), 1);
            assert!(
                !history.contains(&gate.entry()),
                "the uncommitted cancellation must not reach storage"
            );
            assert!(
                cleanup.requests.lock().unwrap().is_empty(),
                "no cancellation has left the target before its intent commits"
            );
            Some(gate)
        } else {
            within(
                SETTLE_TIMEOUT,
                "stdin cancellation before remote delivery",
                cleanup.arrived.notified(),
            )
            .await?;
            let cancellation = cleanup.requests.lock().unwrap()[0].clone();
            let consumer = &cancellation.operation.key().consumer_invocation;
            let target = OwnedAgentId::new(consumer.callee_environment_id, &consumer.callee);
            let history = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
            let records = history.stream_session_records()?;
            assert!(
                records.iter().any(|(_, record)| matches!(
                    record,
                    StreamSessionRecord::ConsumerCancelIntent(_)
                ))
            );
            assert!(
                !records
                    .iter()
                    .any(|(_, record)| matches!(record, StreamSessionRecord::Finished(_))),
                "unfinished cancellation must remain recoverable"
            );
            None
        };
        let blocked_attempts = cleanup.requests.lock().unwrap().len();
        executor = match intent_commit {
            Some(gate) => executor.crash_at_gate(gate).await?,
            None => executor.restart(Teardown::Drop).await?,
        };
        spin_until(
            SETTLE_TIMEOUT,
            "nonempty trigger input control cutoff",
            || async {
                let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
                Ok(
                    if history
                        .stream_terminal_records()?
                        .iter()
                        .any(|(_, record)| {
                            record.origin == StreamTerminalOrigin::Control && record.sequence > 0
                        })
                    {
                        Ok(())
                    } else {
                        Err("no nonempty control cutoff committed".into())
                    },
                )
            },
        )
        .await?;
        {
            let requests = cleanup.requests.lock().unwrap();
            assert!(
                requests.len() > blocked_attempts,
                "restart must retry the committed cancellation"
            );
            if !before_intent {
                assert_eq!(
                    requests[0], requests[blocked_attempts],
                    "repair must cancel the same attachment"
                );
            }
        }
        let before = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        executor = executor.restart(Teardown::Drop).await?;
        let mut body = executor.gate_next_entity_body_start(&call.owned.agent_id);
        executor
            .complete_promise_at(&call.owned, producer_checkpoint.oplog_index)
            .await?;
        within(
            SETTLE_TIMEOUT,
            "reconstructed stdin starter body",
            body.entered(),
        )
        .await?;
        drop(body);
        // The return of the starter cuts off its guest tasks. The producer must first end its
        // promise read, or that call stays open.
        spin_until(
            SETTLE_TIMEOUT,
            "the end of the producer's promise read",
            || async {
                executor.commit_oplog(&call.owned.agent_id).await?;
                let history = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
                let reads = history.starts_of("golem::api::get_promise_result");
                let open = reads
                    .iter()
                    .filter(|start| history.call(start.oplog_index).ends.is_empty())
                    .count();
                // The cutoff promise is not complete, so the ended read is the producer's.
                Ok(if (reads.len(), open) == (2, 1) {
                    Ok(())
                } else {
                    Err(format!("{open} of {} promise reads are open", reads.len()))
                })
            },
        )
        .await?;
        executor
            .complete_promise_at(&call.owned, checkpoint.oplog_index)
            .await?;
        Some(before)
    } else {
        None
    };
    let result = call.result(&executor).await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("expected standalone result")
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("starter failed: {result:?}")
    };
    let Some(SchemaValue::String(id)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected handle ID")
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
    spin_until(SETTLE_TIMEOUT, "standalone stdin completion", || async {
        let history = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        Ok(OplogShape::of(&history)
            .invocations(&[id.id()])
            .ensure_settled()
            .map_err(|error| error.to_string()))
    })
    .await?;
    let history = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let invocation = history.invocation(&id.id());
    assert_eq!(invocation.started.len(), 1);
    assert_eq!(invocation.terminals.len(), 1);
    let PublicOplogEntry::AgentInvocationFinished(finished) = &invocation.terminals[0].entry else {
        anyhow::bail!("expected successful terminal")
    };
    let golem_common::model::oplog::PublicAgentInvocationResult::ExternalTool(result) =
        &finished.result
    else {
        anyhow::bail!("expected tool terminal")
    };
    let PublicExternalToolResult::Success(result) = &result.result else {
        anyhow::bail!("input failed")
    };
    assert_eq!(
        result.result.as_ref().unwrap().value(),
        &SchemaValue::String(
            match mode {
                "trigger-input-ignore" => "0:0",
                "trigger-input-prefix" => "7:1316",
                _ => "6:1272",
            }
            .into()
        )
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    if let Some(before) = before_cutoff {
        assert_eq!(
            history
                .stream_session_records()?
                .iter()
                .filter(|(_, record)| matches!(record, StreamSessionRecord::Finished(_)))
                .count(),
            1,
            "repaired stdin cleanup must finish the target session exactly once"
        );
        let terminals = before.stream_terminal_records()?;
        executor
            .wait_for_status(&call.owned, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let after = executor.get_oplog(&call.owned, OplogIndex::INITIAL).await?;
        assert_eq!(after.stream_terminal_records()?, terminals);
        let items = |history: &[PublicOplogEntryWithIndex]| {
            history
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::StreamItems(items) => Some(items.record.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            items(&after),
            items(&before),
            "replay must accept no additional native bytes"
        );
        assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
        OplogShape::of(&after).assert_settled();
        executor.shutdown_and_wait_for_invocation_loops().await?;
        return Ok(());
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn standalone_stdin_trigger_uses_a_fresh_owner_and_preserves_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_input(
        last_unique_id,
        deps,
        provider,
        caller,
        "trigger-input-native-order",
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn local_stream_rpc_requires_internal_auth_and_the_exact_session_mapping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StandaloneSetup { fixture, executor } =
        StandaloneFixture::start(last_unique_id, deps, provider, caller).await?;
    let rpc = Arc::new(std::sync::Mutex::new(None));
    let mut overrides = fixture.overrides.clone();
    overrides.wrap_rpc = Some(Arc::new({
        let rpc = rpc.clone();
        move |inner| {
            *rpc.lock().unwrap() = Some(inner.clone());
            inner
        }
    }));
    let executor = executor.restart_with(Teardown::Drop, overrides).await?;
    let call = fixture
        .call(
            &executor,
            &IdempotencyKey::fresh().value,
            "trigger-input-native-order",
        )
        .await?;
    let result = call.result(&executor).await?;
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("expected standalone result")
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("starter failed: {result:?}")
    };
    let Some(SchemaValue::String(id)) = result.result.map(|value| value.into_parts().1) else {
        anyhow::bail!("expected handle ID")
    };
    let id: OwnedInvocationId = id.parse().map_err(anyhow::Error::msg)?;
    let tool = ToolName::try_from("streaming").unwrap();
    assert_eq!(id.owner(), &InvocationOwner::Tool(tool.clone()));
    let target = OwnedAgentId::new(
        fixture.context.default_environment_id,
        &golem_common::model::AgentId::standalone_tool_invocation(
            fixture.context.default_environment_id,
            fixture.tools.deployment.registered_tools[&tool].type_id,
            id.id(),
        ),
    );
    assert_ne!(target, call.owned);
    spin_until(SETTLE_TIMEOUT, "standalone stdin completion", || async {
        let history = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        Ok(OplogShape::of(&history)
            .invocations(&[id.id()])
            .ensure_settled()
            .map_err(|error| error.to_string()))
    })
    .await?;
    let history = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    assert!(matches!(
        &history.invocation(&id.id()).terminals[0].entry,
        PublicOplogEntry::AgentInvocationFinished(_)
    ));
    let topologies = history
        .stream_session_records()?
        .into_iter()
        .filter_map(|(_, record)| match record {
            StreamSessionRecord::TopologyPrepared(record)
                if record.attachment.producer_environment_id == call.owned.environment_id
                    && record.attachment.producer == call.owned.agent_id
                    && record.attachment.consumer_environment_id == target.environment_id
                    && record.attachment.consumer == target.agent_id
                    && record.attachment.consumer_invocation.idempotency_key == id.id()
                    && record.mapping.role == SessionStreamRole::ToolStdin =>
            {
                Some(record)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(topologies.len(), 1, "one committed stdin attachment");
    let topology = &topologies[0];
    let mut control = StreamAttachmentControlRequest {
        format_version: topology.format_version,
        mapping: Some(topology.mapping.clone()),
        operation: StreamAttachmentControlOperation::Prepare {
            key: topology.attachment.clone(),
            now_millis: Timestamp::now_utc().to_millis(),
        },
    };
    let user_auth = executor.auth_ctx();
    let AuthCtx::User(user) = &user_auth else {
        anyhow::bail!("expected user auth")
    };
    assert!(user.effective_surface.lower.is_empty());
    assert!(user.effective_surface.upper.is_empty());
    let agent_auth = AuthCtx::agent_with_effective_surface(
        user.account_id,
        user.account_email.clone(),
        user.effective_surface.clone(),
    );
    let rpc = rpc.lock().unwrap().clone().unwrap();
    let mut read = AttachedStreamSegmentRequest {
        format_version: control.format_version,
        attachment: control.operation.key().clone(),
        mapping: control.mapping.clone().unwrap(),
        after: None,
        through: None,
        wait_for_events: false,
    };

    let error = rpc
        .control_durable_stream_attachment(control.clone(), &user_auth)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        DurableStreamRemoteError::Other(RpcError::from(WorkerExecutorError::invalid_request(
            "durable stream attachment control requires an authenticated internal caller"
        )))
    );
    let error = rpc
        .read_durable_stream_segment(
            DurableStreamReadRequest::AttachedConsumer(Box::new(read.clone())),
            &user_auth,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        DurableStreamRemoteError::Other(RpcError::from(WorkerExecutorError::invalid_request(
            "durable stream segment reads require an authenticated internal caller"
        )))
    );

    control.mapping = None;
    let error = rpc
        .control_durable_stream_attachment(control, &agent_auth)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        DurableStreamRemoteError::Other(RpcError::from(WorkerExecutorError::invalid_request(
            "routed durable stream attachment control requires the exact session mapping"
        )))
    );
    read.mapping.handle.expected_producer_fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
    let error = rpc
        .read_durable_stream_segment(
            DurableStreamReadRequest::AttachedConsumer(Box::new(read)),
            &agent_auth,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        DurableStreamRemoteError::Other(RpcError::from(WorkerExecutorError::invalid_request(
            "malformed durable stream segment request"
        )))
    );
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn standalone_stdin_cutoff_releases_the_open_caller_producer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_input(
        last_unique_id,
        deps,
        provider,
        caller,
        "trigger-input-ignore",
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn standalone_stdin_reconstructs_the_recorded_nonempty_cutoff_prefix(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_input(
        last_unique_id,
        deps,
        provider,
        caller,
        "trigger-input-prefix",
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn standalone_stdin_cleanup_is_discovered_after_result_before_cancel_intent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    standalone_input(
        last_unique_id,
        deps,
        provider,
        caller,
        "trigger-input-prefix",
        true,
    )
    .await
}

async fn input_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    reconstruct: bool,
    repair: bool,
    fail: bool,
    ignore: bool,
) -> anyhow::Result<()> {
    let gate = Arc::new(AcceptedToolGate::default());
    gate.hold.store(repair, Ordering::SeqCst);
    let http = start_native_order_http_server(None).await;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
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
    let key = agent_key!("ToolStreamingCaller", "trigger-input");
    let mut env = checkpoints.agent_env("CALLER");
    env.insert("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string());
    let owner = fixture
        .executor
        .start_agent_with(&fixture.caller.id, key.clone(), env, Vec::new())
        .await?;
    // More than one attachment buffer, with a position-sensitive checksum.
    let bytes: Vec<u8> = (0..73_117).map(|i| ((i * 17 + 29) % 251) as u8).collect();
    let invocation_key = IdempotencyKey::fresh();
    let pause = reconstruct && !repair;
    let input = data_value!(
        bytes.clone(),
        pause,
        fail,
        if ignore { "ignore" } else { "read" }
    );
    let calling = tokio::spawn({
        let executor = fixture.executor.clone();
        let component = fixture.caller.clone();
        let key = key.clone();
        let invocation_key = invocation_key.clone();
        let input = input.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &key,
                    &invocation_key,
                    "trigger_input",
                    input,
                )
                .await
        }
    });
    let checkpoint = if pause {
        let checkpoint = checkpoints.reach("trigger-input-produced-first").await?;
        wait_for_promise_checkpoint_to_await(&fixture.executor, &owner.agent_id, &checkpoint)
            .await?;
        spin_until(SETTLE_TIMEOUT, "committed trigger stdin prefix", || async {
            let history = fixture
                .executor
                .get_oplog(&owner, OplogIndex::INITIAL)
                .await?;
            let records = history
                .iter()
                .filter_map(|entry| {
                    if let PublicOplogEntry::StreamItems(items) = &entry.entry {
                        Some(StreamItemsRecord::from_value(items.record.value()))
                    } else {
                        None
                    }
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(anyhow::Error::msg)?;
            let count: usize = records
                .iter()
                .map(|record| record.payload.logical_item_count())
                .sum();
            Ok(
                if count == 7 && history.stream_terminal_records()?.is_empty() {
                    Ok(())
                } else {
                    Err(format!(
                        "expected seven committed nonterminal bytes, got {count}"
                    ))
                },
            )
        })
        .await?;
        Some(checkpoint)
    } else {
        None
    };
    if repair {
        within(
            SETTLE_TIMEOUT,
            "stdin acceptance before caller End",
            gate.arrived.notified(),
        )
        .await?;
        let history = fixture
            .executor
            .get_oplog(&owner, OplogIndex::INITIAL)
            .await?;
        assert!(
            history
                .call(history.starts_of(TRIGGER_FN)[0].oplog_index)
                .ends
                .is_empty()
        );
    }
    let id = if reconstruct {
        fixture.executor = fixture
            .executor
            .abort_and_restart(calling, Teardown::Drop)
            .await?;
        if let Some(checkpoint) = checkpoint {
            fixture
                .executor
                .complete_promise_at(&owner, checkpoint.oplog_index)
                .await?;
        }
        fixture
            .executor
            .invoke_and_await_agent_with_key(
                &fixture.caller,
                &key,
                &invocation_key,
                "trigger_input",
                input,
            )
            .await?
    } else {
        calling.await??
    }
    .into_typed::<String>()?;
    let owned: OwnedInvocationId = id.parse().map_err(anyhow::Error::msg)?;
    assert_eq!(owned.owner(), &InvocationOwner::Agent(owner.agent_id));
    if fail {
        let count = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &key,
                "await_input_failure",
                data_value!(id.clone()),
            )
            .await?
            .into_typed::<u64>()?;
        assert_eq!(
            count, 7,
            "the producer failure must follow its committed prefix"
        );
        assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    } else {
        let result = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &key,
                "await_trigger",
                data_value!(id.clone()),
            )
            .await?
            .into_typed::<String>()?;
        let expected = if ignore {
            "0:0".into()
        } else {
            let checksum: u64 = bytes
                .iter()
                .zip(1_u64..)
                .map(|(byte, position)| u64::from(*byte) * position)
                .sum();
            format!("{}:{checksum}", bytes.len())
        };
        assert_eq!(result, expected);
        assert_eq!(http.effects.load(Ordering::SeqCst), 1);
    }
    let before = settled_trigger_history(&fixture.executor, &owner).await?;
    assert_eq!(before.invocation(&owned.id()).started.len(), 1);
    assert_eq!(before.invocation(&owned.id()).terminals.len(), 1);
    {
        let accepted = gate.accepted.lock().unwrap();
        assert_eq!(accepted.len(), if repair { 2 } else { 1 });
        let request = &accepted[0].0;
        assert!(request.external_tool.as_ref().unwrap().stdin);
        assert!(!request.durable_input_mappings.is_empty());
        if repair {
            assert_eq!(request.request_key, accepted[1].0.request_key);
            assert_eq!(
                request.durable_input_mappings,
                accepted[1].0.durable_input_mappings
            );
            assert_eq!(accepted[0].1.idempotency_key, accepted[1].1.idempotency_key);
        }
    }
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "replay_probe", data_value!())
        .await?;
    assert_eq!(
        gate.attempts.load(Ordering::SeqCst),
        if repair { 2 } else { 1 },
        "completed replay never admits again"
    );
    settled_trigger_history(&fixture.executor, &owner).await?;
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn same_owner_trigger_transfers_stdin_before_serial_target_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    input_case(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        false,
        false,
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trigger_stdin_producer_reconstructs_after_committed_prefix(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    input_case(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        false,
        false,
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trigger_stdin_repairs_lost_acceptance_with_the_same_stream_mapping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    input_case(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        true,
        false,
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trigger_stdin_failure_preserves_the_prefix_and_typed_tool_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    input_case(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        false,
        true,
        false,
    )
    .await
}

#[test]
#[timeout("3m")]
async fn trigger_stdin_cutoff_does_not_hold_caller_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    input_case(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        false,
        false,
        true,
    )
    .await
}

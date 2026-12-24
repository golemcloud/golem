// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use super::external_tool_stdio::{
    EndedExternalToolCall, ExternalToolSession, StdinClose, StreamingToolAgent,
    start_an_agent_with_the_streaming_tool, start_an_external_native_run,
    start_an_external_tool_call, start_external_run_of, start_external_streaming_run,
    stdin_close_request_after, stdout_of_a_successful_run, the_agent_answers_after_a_restart,
};
use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, RustProviderFixture, TOOL_OUTPUT_WRITE_FN,
    ToolCallerFixture, assert_cooperatively_cancelled_tool_body, native_deployment_state,
    start_probe_effect_server, wait_for_promise_checkpoint_to_await,
};
use super::*;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::Teardown;
use test_r::test;

#[test]
#[timeout("5m")]
async fn a_tool_cannot_report_cancellation_without_its_own_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let StreamingToolAgent {
        context,
        executor,
        worker_id: worker,
    } = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        "unrequested-tool-cancellation",
        Default::default(),
    )
    .await?;
    let mut session =
        start_external_streaming_run(&executor, &context, &worker.agent_id, "unrequested-cancel")
            .await?;
    let mut result_seen = false;
    while let Some(response) = session.responses.message().await? {
        if let Some(invocation_response::Response::Result(result)) = response.response {
            let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
                anyhow::bail!("expected a tool result");
            };
            let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
            assert!(
                matches!(result, PublicExternalToolResult::Failure(
                    SerializableToolRpcError::RemoteInternalError(ref message)
                ) if message.contains("without its own committed cancel request")),
                "{result:?}"
            );
            result_seen = true;
        }
    }
    assert!(result_seen);
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        !history
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::InvocationCancelRequested(_)))
    );
    drop(session);
    // The completed replay of the call must reproduce the recorded rejection, not `Cancelled`.
    the_agent_answers_after_a_restart(
        EndedExternalToolCall {
            stdout_after_marker: String::new(),
            agent: StreamingToolAgent {
                context,
                executor,
                worker_id: worker,
            },
        },
        "streaming",
    )
    .await
}

#[test]
#[timeout("5m")]
async fn external_tool_cancel_reaches_its_command_and_preserves_the_commands_outcome(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (mode, cancelled) in [("cooperative-cancel", true), ("cooperative-success", false)] {
        let mut call = start_an_external_tool_call(
            last_unique_id,
            deps,
            provider,
            caller,
            mode,
            Default::default(),
        )
        .await?;
        let invocation = call.session.accepted.idempotency_key.unwrap().into();
        assert!(
            call.agent
                .executor
                .cancel_invocation(&call.agent.worker_id, &invocation)
                .await?
        );
        let mut result_seen = false;
        let mut finished = false;
        tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(response) = call.session.responses.message().await? {
                match response.response {
                    Some(invocation_response::Response::OutputItem(item)) => {
                        call.stdout.extend(item.packed_u8);
                    }
                    Some(invocation_response::Response::Result(result)) => {
                        let Some(invocation_session_result::Result::ToolResult(result)) =
                            result.result
                        else {
                            anyhow::bail!("expected a tool result");
                        };
                        let result: PublicExternalToolResult =
                            result.try_into().map_err(anyhow::Error::msg)?;
                        if cancelled {
                            assert!(
                                matches!(
                                    result,
                                    PublicExternalToolResult::Failure(
                                        SerializableToolRpcError::Cancelled
                                    )
                                ),
                                "{result:?}"
                            );
                        } else {
                            assert!(
                                matches!(result, PublicExternalToolResult::Success(_)),
                                "{result:?}"
                            );
                        }
                        result_seen = true;
                    }
                    Some(invocation_response::Response::Finished(_)) => finished = true,
                    _ => {}
                }
            }
            anyhow::Ok(())
        })
        .await??;
        assert!(result_seen && finished);
        assert_eq!(call.stdout, b"marker:cancel-observed");
        let history = call
            .agent
            .executor
            .get_oplog(&call.agent.worker_id, OplogIndex::INITIAL)
            .await?;
        let entity_requests = history
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::InvocationCancelRequested(request) => {
                    request.entity_parent_start_index
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            entity_requests.len(),
            1,
            "one request reaches the accepted command"
        );
        assert_eq!(
            history
                .iter()
                .filter(|entry| matches!((&entry.entry, &entry.attribution),
                    (PublicOplogEntry::InvocationCancelDelivered(_),
                        PublicOplogEntryAttribution::Entity(entity))
                        if entity.invocation.start_index == entity_requests[0]
                ))
                .count(),
            1
        );
        drop(call.session);
        the_agent_answers_after_a_restart(
            EndedExternalToolCall {
                stdout_after_marker: "cancel-observed".to_string(),
                agent: call.agent,
            },
            "streaming",
        )
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("5m")]
async fn native_tool_observes_a_request_without_aborting_its_handler(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut call =
        start_an_external_native_run(last_unique_id, deps, caller, "wait-cancel").await?;
    call.read_stdout_until_it_is("native:started").await?;
    let invocation = call.session.accepted.idempotency_key.unwrap().into();
    assert!(
        call.agent
            .executor
            .cancel_invocation(&call.agent.worker_id, &invocation)
            .await?
    );
    stdout_of_a_successful_run(&mut call.session.responses, "native cooperative return").await?;
    drop(call.session);
    the_agent_answers_after_a_restart(
        EndedExternalToolCall {
            stdout_after_marker: String::new(),
            agent: call.agent,
        },
        "native-streaming",
    )
    .await
}

#[test]
#[timeout("5m")]
async fn retained_native_cancellation_wait_releases_its_body_before_it_is_polled_again(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use futures::FutureExt;
    use golem_worker_executor_test_utils::NativeCancellationProbe;

    let probe = Arc::new(NativeCancellationProbe::default());
    let mut metadata = native_streaming_tool_metadata();
    metadata.commands.nodes[0].name = "native-streaming".to_string();
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides {
            native_tool_metadata: Some(metadata.clone()),
            native_cancellation_probe: Some(probe.clone()),
            ..Default::default()
        },
    )
    .await?;
    fixture.deploy(native_deployment_state(
        fixture.context.account_id,
        CALLER_AGENT_TYPE,
        metadata,
        native_test_tool_metadata(),
    ));
    let ToolCallerFixture {
        context,
        executor,
        caller: component,
        ..
    } = fixture;
    let worker = executor
        .start_agent(
            &component.id,
            agent_key!(CALLER_AGENT_TYPE, "retained-native-cancel"),
        )
        .await?;
    let ExternalToolSession {
        sender,
        mut responses,
        accepted,
    } = start_external_run_of(
        &executor,
        &context,
        &worker.agent_id,
        "native-streaming",
        "retain-cancel-wait",
    )
    .await?;
    let mut stdout = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while stdout.len() < b"native:started".len() {
            match responses
                .message()
                .await?
                .and_then(|response| response.response)
            {
                Some(invocation_response::Response::OutputItem(item)) => {
                    stdout.extend(item.packed_u8)
                }
                Some(invocation_response::Response::InputAck(_)) => {}
                other => anyhow::bail!("expected the native marker, got {other:?}"),
            }
        }
        anyhow::Ok(())
    })
    .await??;
    assert_eq!(stdout, b"native:started");
    sender
        .send(stdin_close_request_after(&accepted, StdinClose::End, 0))
        .await?;
    stdout_of_a_successful_run(&mut responses, "retained native wait").await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if executor
                .active_entity_metadata(&worker)
                .await
                .is_none_or(|active| active.slots.iter().all(|slot| slot.invocations.is_empty()))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    executor.commit_oplog(&worker.agent_id).await?;
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let wait = before
        .iter()
        .find(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::agent::invocation-context::cancel-requested"
            )
        })
        .expect("the retained wait has an admitted durable call")
        .oplog_index;
    assert!(
        before.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == wait
        )),
        "the body closes the call before releasing the retained future"
    );
    let mut observations = std::mem::take(&mut *probe.observations.lock().unwrap());
    assert_eq!(observations.len(), 1);
    assert!(observations[0].as_mut().now_or_never().is_none());
    drop(observations);
    executor.commit_oplog(&worker.agent_id).await?;
    let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        after, before,
        "polling or dropping an escaped wait adds no late cleanup"
    );
    Ok(())
}

#[test]
#[timeout("8m")]
async fn explicit_nested_cancellation_preserves_input_and_writer_boundaries_across_restarts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (setup, writer_mode) in [
        ("before-setup", "completed"),
        ("after-handle", "completed"),
        ("prefix", "completed"),
        ("prefix", "pending"),
        ("prefix", "before-write"),
        ("prefix", "ignore"),
        ("prefix", "normal"),
    ] {
        let fixture = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides {
                configure: Some(Arc::new(|config| {
                    config.limits.max_tool_attachment_bytes = 64
                })),
                ..Default::default()
            },
        )
        .await?;
        fixture.deploy(fixture.provider_deployment());
        let RustProviderFixture {
            mut executor,
            caller: caller_component,
            ..
        } = fixture;
        let mut checkpoints = PromiseCheckpointServer::start().await?;
        let (effect_port, mut effects, effect_server) = start_probe_effect_server().await;
        let agent = agent_key!(
            CALLER_AGENT_TYPE,
            format!("nested-cancel-{setup}-{writer_mode}")
        );
        let worker = executor
            .start_agent_with(
                &caller_component.id,
                agent.clone(),
                checkpoints
                    .agent_env("PROVIDER")
                    .into_iter()
                    .chain([(
                        "MIDDLEWARE_PROBE_EFFECT_PORT".to_string(),
                        effect_port.to_string(),
                    )])
                    .collect::<HashMap<_, _>>(),
                Vec::new(),
            )
            .await?;
        let key = IdempotencyKey::fresh();
        let invocation_id = executor
            .external_invocation_key(&worker.agent_id, &key, "cooperative_nested_cancellation")
            .await?;
        let mode = format!("{setup}:{writer_mode}");
        let invoke = |executor: &TestWorkerExecutor| {
            let executor = executor.clone();
            let component = caller_component.clone();
            let agent = agent.clone();
            let key = key.clone();
            let mode = mode.clone();
            tokio::spawn(async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &agent,
                        &key,
                        "cooperative_nested_cancellation",
                        data_value!(mode),
                    )
                    .await
            })
        };
        let mut call = invoke(&executor);
        let early = setup != "prefix";
        let mut body_gate = None;
        if early {
            let checkpoint = checkpoints.reach("nested-parent-before-setup").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint).await?;
            body_gate = Some(executor.gate_next_entity_body_start(&worker.agent_id));
            if setup == "before-setup" {
                assert!(executor.cancel_invocation(&worker, &invocation_id).await?);
            }
            executor
                .complete_promise(
                    &worker.environment_id,
                    &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                    vec![],
                )
                .await?;
            if setup == "after-handle" {
                let checkpoint = checkpoints.reach("nested-parent-after-handle").await?;
                wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint)
                    .await?;
                assert!(executor.cancel_invocation(&worker, &invocation_id).await?);
                executor
                    .complete_promise(
                        &worker.environment_id,
                        &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                        vec![],
                    )
                    .await?;
            }
            tokio::time::timeout(
                Duration::from_secs(30),
                body_gate.as_mut().unwrap().entered(),
            )
            .await?;
        }
        let mut prefix = None;
        let mut write_gate = None;
        let mut post_drop_gate = None;
        if !early {
            let checkpoint = checkpoints.reach("nested-child-prefix").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint).await?;
            assert_eq!(effects.recv().await.as_deref(), Some("cooperative-prefix"));
            if matches!(writer_mode, "pending" | "before-write") {
                if writer_mode == "before-write" {
                    write_gate = Some(executor.gate_next_replay_access_admission(
                        &worker.agent_id,
                        "tool-output-writer::write",
                        ReplayAdmissionStage::BeforeLiveStart,
                    ));
                }
                executor
                    .complete_promise(
                        &worker.environment_id,
                        &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                        vec![],
                    )
                    .await?;
                if let Some(gate) = write_gate.as_mut() {
                    tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
                    post_drop_gate = Some(executor.gate_next_replay_access_admission(
                        &worker.agent_id,
                        "tool-output-writer::write",
                        ReplayAdmissionStage::BeforeLiveStart,
                    ));
                } else {
                    tokio::time::timeout(Duration::from_secs(30), async {
                        loop {
                            if executor.active_entity_metadata(&worker).await.is_some_and(
                                |active| {
                                    active.tool_operations.operations.iter().any(|operation| {
                                        operation.stdout.as_ref().is_some_and(|output| {
                                            output.buffered_bytes == 25
                                                && output.delivered_bytes == 0
                                                && output.accepted_bytes == 25
                                                && output.capacity_bytes == 64
                                                && output.producer_operation_active
                                        })
                                    })
                                },
                            ) {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await?;
                }
            } else {
                prefix = Some(checkpoint);
            }
            if writer_mode != "normal" {
                assert!(executor.cancel_invocation(&worker, &invocation_id).await?);
            }
        }
        let child = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                executor.commit_oplog(&worker.agent_id).await?;
                let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let bodies = history.iter().filter(|entry| matches!(&entry.entry,
                    PublicOplogEntry::Start(start) if start.function_name == ENTITY_INVOKE_FN
                )).collect::<Vec<_>>();
                if bodies.len() == 2 {
                    let child = bodies[1].oplog_index;
                    if writer_mode == "normal"
                        || history.iter().any(|entry| {
                            matches!(&entry.entry,
                                PublicOplogEntry::InvocationCancelRequested(request)
                                    if request.entity_parent_start_index == Some(child)
                            )
                        })
                    {
                        break anyhow::Ok(child);
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        if let Some(mut gate) = post_drop_gate {
            // The next write is the suffix after the signal won the race. Its admission
            // proves the guest dropped the first write, whose host-owned initiation remains.
            tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
            write_gate.take().expect("pre-Start write gate").release();
            gate.release();
        }
        // The completed writer and setup cases retain the request before the child can
        // construct its signal future. Recovery must still replay both input items first.
        if !matches!(writer_mode, "pending" | "before-write") {
            let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert!(!before.iter().any(|entry| matches!((&entry.entry, &entry.attribution),
                (PublicOplogEntry::InvocationCancelDelivered(_), PublicOplogEntryAttribution::Entity(entity))
                    if entity.invocation.start_index == child
            )));
            executor.simulated_crash(&worker).await?;
            call.abort();
            let _ = call.await;
            drop(body_gate.take());
            executor = executor.restart(Teardown::Drop).await?;
            call = invoke(&executor);
            if early {
                let checkpoint = checkpoints.reach("nested-child-prefix").await?;
                wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint)
                    .await?;
                assert_eq!(effects.recv().await.as_deref(), Some("cooperative-prefix"));
                prefix = Some(checkpoint);
            }
            let checkpoint = prefix.take().unwrap();
            executor
                .complete_promise(
                    &worker.environment_id,
                    &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                    vec![],
                )
                .await?;
        }
        let result = tokio::time::timeout(Duration::from_secs(60), call)
            .await???
            .into_typed::<(bool, Vec<u8>)>()?;
        let cancelled = !matches!(writer_mode, "ignore" | "normal");
        // The caller requests the parent's cancellation by dropping its call, so it sees the
        // call cancelled also when the bodies ignore the request and complete normally.
        let caller_cancelled = writer_mode != "normal";
        let expected = if cancelled {
            b"first:alphasecond:beta-17:cancelled".as_slice()
        } else {
            b"first:alphasecond:beta-17:normal".as_slice()
        };
        assert_eq!(result, (caller_cancelled, expected.to_vec()), "{mode}");
        assert_eq!(
            executor
                .get_file_contents(&worker, "/cooperative-prefix.bin")
                .await?
                .as_ref(),
            b"first:alphasecond:beta-17"
        );
        executor.commit_oplog(&worker.agent_id).await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let child_deliveries = history.iter().filter(|entry| matches!((&entry.entry, &entry.attribution),
            (PublicOplogEntry::InvocationCancelDelivered(_), PublicOplogEntryAttribution::Entity(entity))
                if entity.invocation.start_index == child
        )).count();
        assert_eq!(child_deliveries, usize::from(cancelled));
        let child_requests = history.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::InvocationCancelRequested(request) if request.entity_parent_start_index == Some(child)
        )).count();
        assert_eq!(child_requests, usize::from(writer_mode != "normal"));
        let bodies = history
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) if start.function_name == ENTITY_INVOKE_FN => {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(bodies.len(), 2);
        for body in &bodies {
            let terminals = history
                .iter()
                .filter(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => end.start_index == *body,
                    PublicOplogEntry::Cancelled(end) => end.start_index == *body,
                    _ => false,
                })
                .collect::<Vec<_>>();
            assert_eq!(terminals.len(), 1, "one terminal for {body}: {mode}");
            if cancelled {
                assert_cooperatively_cancelled_tool_body(&history, *body);
            }
        }
        use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteOutcome;
        use golem_common::model::oplog::{
            HostRequestToolAttachmentWrite, HostResponseToolAttachmentWrite,
        };
        let writes = history
            .iter()
            .filter_map(|entry| match (&entry.entry, &entry.attribution) {
                (PublicOplogEntry::Start(start), PublicOplogEntryAttribution::Entity(entity))
                    if entity.invocation.start_index == child
                        && start.function_name == TOOL_OUTPUT_WRITE_FN =>
                {
                    Some((
                        entry.oplog_index,
                        HostRequestToolAttachmentWrite::from_value(
                            start.request.as_ref().expect("write request").value(),
                        )
                        .expect("typed write request"),
                    ))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let prefix_writes = writes
            .iter()
            .filter(|(_, write)| write.request.matches_input(b"first:alphasecond:beta-17"))
            .collect::<Vec<_>>();
        assert_eq!(prefix_writes.len(), 1);
        let prefix_start = prefix_writes[0].0;
        let prefix_ends = history
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::End(end) if end.start_index == prefix_start => Some(end),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(prefix_ends.len(), 1);
        assert_eq!(
            HostResponseToolAttachmentWrite::from_value(
                prefix_ends[0]
                    .response
                    .as_ref()
                    .expect("write response")
                    .value()
            )?
            .outcome,
            ToolAttachmentWriteOutcome::Accepted
        );
        assert_eq!(
            history
                .iter()
                .filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == prefix_start))
                .count(),
            1
        );
        let pending_writes = writes
            .iter()
            .filter(|(_, write)| write.request.matches_input(&[0x93; 64]))
            .collect::<Vec<_>>();
        assert_eq!(
            pending_writes.len(),
            usize::from(matches!(writer_mode, "pending" | "before-write"))
        );
        if let Some((pending, _)) = pending_writes.first().copied() {
            let child_end = assert_cooperatively_cancelled_tool_body(&history, child);
            let cleanup = history
                .iter()
                .filter(|entry| {
                    matches!(&entry.entry,
                PublicOplogEntry::Cancelled(end) if end.start_index == *pending)
                })
                .collect::<Vec<_>>();
            assert_eq!(cleanup.len(), 1);
            assert!(cleanup[0].oplog_index < child_end);
            assert!(!history.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::End(end) if end.start_index == *pending)));
        }
        assert!(
            effects.try_recv().is_err(),
            "the external effect repeated before completion"
        );
        let executor = executor.restart(Teardown::Drop).await?;
        let replayed: String = tokio::time::timeout(
            Duration::from_secs(60),
            executor.invoke_and_await_agent(
                &caller_component,
                &agent,
                "replay_probe",
                data_value!(),
            ),
        )
        .await??
        .into_typed()?;
        assert_eq!(replayed, "replayed");
        assert_eq!(
            invoke(&executor).await??.into_typed::<(bool, Vec<u8>)>()?,
            result
        );
        let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            &after[..history.len()],
            history.as_slice(),
            "completed history changed: {mode}"
        );
        let scoped = |entries: &[PublicOplogEntryWithIndex]| {
            entries
                .iter()
                .filter(|entry| match (&entry.entry, &entry.attribution) {
                    (_, PublicOplogEntryAttribution::Entity(entity)) => {
                        bodies.contains(&entity.invocation.start_index)
                    }
                    (PublicOplogEntry::InvocationCancelRequested(request), _) => request
                        .entity_parent_start_index
                        .is_some_and(|body| bodies.contains(&body)),
                    (PublicOplogEntry::End(end), _) => bodies.contains(&end.start_index),
                    _ => false,
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            scoped(&after),
            scoped(&history),
            "completed replay appended scoped work: {mode}"
        );
        assert_eq!(
            executor
                .get_file_contents(&worker, "/cooperative-prefix.bin")
                .await?
                .as_ref(),
            b"first:alphasecond:beta-17"
        );
        assert!(
            effects.try_recv().is_err(),
            "completed replay repeated the external effect"
        );
        drop(checkpoints);
        effect_server.abort();
    }
    Ok(())
}

/// The host fails while an import waits for its tool, whose body is still open. The guest did not
/// drop the import, so recovery runs the body to its own result and no cancel request is recorded.
#[test]
#[timeout("4m")]
async fn a_host_failure_of_a_nested_wait_does_not_cancel_the_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "nested-wait-host-failure");
    let worker = executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            checkpoints.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let loads_before_failure = executor.instance_load_count(&worker.agent_id);
    executor.fail_next_oplog_start(
        &worker.agent_id,
        HostFunctionName::GolemToolAwaitInvokeResults,
    );

    let call = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent,
        "middleware_probe_once",
        data_value!("early-child(wait)"),
    );
    // The body ends only after the test completes the promise of its checkpoint. Recovery can
    // run the body again from the start, which then reaches the checkpoint again.
    let release_bodies = async {
        while let Some(checkpoint) = checkpoints.recv().await {
            let promise = executor.promise_id(&worker, checkpoint.oplog_index).await?;
            executor
                .complete_promise(&worker.environment_id, &promise, vec![])
                .await?;
        }
        anyhow::Ok(())
    };
    let result: String = tokio::select! {
        result = call => result?.into_typed()?,
        released = release_bodies => {
            released?;
            anyhow::bail!("the checkpoint server stopped before the invocation finished")
        }
    };
    assert_eq!(result, "leaf(early-child(wait))");

    assert!(
        executor.instance_load_count(&worker.agent_id) > loads_before_failure,
        "the injected failure must reconstruct the agent"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(oplog.starts_of(ENTITY_INVOKE_FN).len(), 1);
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::InvocationCancelRequested(_))),
        0,
        "{}",
        oplog.describe()
    );
    Ok(())
}

// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    RedactionEvidence, StreamEvidence, assert_evidence, empty_middleware_parameters,
    install_middleware_chain_from_source, native_deployment_state, output_redaction_parameters,
    rust_provider_deployment,
};
use super::support::{assert_one_terminal_before_finished, entity_starts};
use super::*;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("audit_middleware")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("rate_limit_middleware")]
    PrecompiledComponent
);

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn universal_middleware_preserves_native_modes_effects_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".to_string();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let middleware_component = executor
        .component(
            &context.default_environment_id,
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-native-middleware-acceptance")
        .store()
        .await?;
    let middleware_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let universal = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-pass-through")
        .expect("streaming universal middleware fixture");
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("native-streaming").unwrap();
    let mut deployment = native_deployment_state(
        context.account_id,
        agent_type.0.as_str(),
        streaming,
        native_test_tool_metadata(),
    );
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(
            universal.name.as_str(),
            empty_middleware_parameters(universal),
        )],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "native-middleware-acceptance");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let helper_effects_before = executor.native_test_helper_effect_count();
    let evidence: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "native_modes_stream_cancel_overlap",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        &evidence[..6],
        [
            "sync",
            "fire-and-forget",
            "async",
            "stream",
            "cancel",
            "overlap"
        ]
    );
    assert_eq!(evidence[6], "5");
    let helper_effects = executor.native_test_helper_effect_count();
    assert_eq!(helper_effects, helper_effects_before + 1);

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let native_leaves = oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(parameters)
                    if parameters.function_name == "golem::entity::invoke"
            ) && matches!(
                &entry.attribution,
                PublicOplogEntryAttribution::Entity(entity)
                    if entity.invocation.entity.kind == PublicAgentEntityKind::Tool
                        && entity.invocation.entity.name == "native-streaming"
                        && entity.ancestors.last().is_some_and(|ancestor|
                            ancestor.entity.kind == PublicAgentEntityKind::ToolMiddleware
                                && ancestor.entity.name == "streaming-universal-pass-through")
            )
        })
        .count();
    assert!(
        native_leaves >= 6,
        "every native call mode must enter through middleware"
    );

    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    let count: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "native_effect_count",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(count, "5");
    assert_eq!(executor.native_test_helper_effect_count(), helper_effects);

    let replayed_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let replayed_native_leaves = replayed_oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(parameters)
                    if parameters.function_name == "golem::entity::invoke"
            ) && matches!(
                &entry.attribution,
                PublicOplogEntryAttribution::Entity(entity)
                    if entity.invocation.entity.kind == PublicAgentEntityKind::Tool
                        && entity.invocation.entity.name == "native-streaming"
                        && entity.ancestors.last().is_some_and(|ancestor|
                            ancestor.entity.kind == PublicAgentEntityKind::ToolMiddleware
                                && ancestor.entity.name == "streaming-universal-pass-through")
            )
        })
        .count();
    assert_eq!(replayed_native_leaves, native_leaves + 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn output_redaction_preserves_structured_stream_error_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let middleware_component = executor
        .component(
            &context.default_environment_id,
            "golem_output_redaction_release",
        )
        .name("golem:output-redaction-acceptance")
        .store()
        .await?;
    let provider_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let middleware_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join("golem_output_redaction_release.wasm"),
        false,
        true,
    )
    .await?;
    let redaction = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "output-redaction")
        .expect("output-redaction middleware metadata");
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools,
    )
    .bound_to(agent_type.0.as_str())
    .build();
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &ToolName::try_from("middleware-probe").unwrap(),
        middleware_component.id,
        middleware_component.revision,
        "golem:output-redaction",
        &middleware_metadata.tool_middlewares,
        vec![(
            redaction.name.as_str(),
            output_redaction_parameters(redaction, vec![("$", "secret", "[redacted]")], vec![]),
        )],
    );
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &ToolName::try_from("streaming").unwrap(),
        middleware_component.id,
        middleware_component.revision,
        "golem:output-redaction",
        &middleware_metadata.tool_middlewares,
        vec![(
            redaction.name.as_str(),
            output_redaction_parameters(redaction, vec![], vec![("marker:", "[redacted]")]),
        )],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "output-redaction");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let structured: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("visible-secret"),
        )
        .await?
        .into_typed()?;
    assert_eq!(structured, "leaf(visible-[redacted])");

    let declared: RedactionEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "redaction_stream_case",
            data_value!("declared-error"),
        )
        .await?
        .into_typed()?;
    assert_eq!(declared.output, b"[redacted]");
    assert_eq!(declared.stdout_terminal, "finished");
    assert_eq!(declared.stderr_terminal, "absent");
    assert!(declared.outcome.contains("Declared"));

    let failed: RedactionEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "redaction_stream_case",
            data_value!("stream-failure-success"),
        )
        .await?
        .into_typed()?;
    assert_eq!(failed.output, b"[redacted]");
    assert_eq!(
        failed.stdout_terminal,
        "failed:ByteStreamFailure::Failed(\"stream producer failed\")"
    );
    assert_eq!(failed.stderr_terminal, "absent");
    assert_eq!(failed.outcome, "ok");

    let dual: RedactionEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "redaction_dual_case",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(dual.output, b"[redacted]");
    assert_eq!(dual.stdout_terminal, "finished");
    assert_eq!(dual.stderr, b"stderr-visible");
    assert_eq!(dual.stderr_terminal, "finished");
    assert_eq!(dual.outcome, "ok");

    let before_replay = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let leaf_starts = entity_starts(&before_replay, PublicAgentEntityKind::Tool, "streaming").len();
    assert_eq!(leaf_starts, 3);
    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    let reconstructed: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/redaction-replay-output"),
        )
        .await?
        .into_typed()?;
    assert_eq!(reconstructed.as_bytes(), b"[redacted]");
    let after_replay = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        entity_starts(&after_replay, PublicAgentEntityKind::Tool, "streaming").len(),
        leaf_starts,
        "completed replay must not rerun either streaming leaf"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn incapable_middleware_preserves_capable_streaming_and_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    setup_probe_chain!(
        last_unique_id,
        deps,
        provider,
        caller,
        &["streaming-universal-pass-through"],
        context,
        environment_state,
        executor,
        _provider_component,
        caller_component,
        middleware_metadata,
        agent_type,
        deployment
    );
    let middleware = deployment
        .registered_tool_middlewares
        .values()
        .next()
        .unwrap();
    let ToolMiddlewareSource::Component {
        component_id,
        component_revision,
        ..
    } = middleware.source.clone();
    let definition = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-pass-through")
        .unwrap();
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &ToolName::try_from("capable-streaming").unwrap(),
        component_id,
        component_revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(
            definition.name.as_str(),
            empty_middleware_parameters(definition),
        )],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-capable-stream");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let input = b"capable-inner-through-incapable-outer-37".to_vec();
    let result: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect_capable",
            data_value!("/decorated-capable.bin", input.clone()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&result, &input, 1, input.len() as u64);
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/decorated-capable.bin")
            .await?,
        input
    );
    let dual_size = 97_u64;
    let dual: Vec<Vec<u8>> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect_capable_dual",
            data_value!("/decorated-capable-dual.bin", dual_size),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        dual,
        vec![
            vec![b'o'; dual_size as usize],
            vec![b'e'; dual_size as usize]
        ]
    );
    executor.simulated_crash(&worker_id).await?;
    let next = b"fresh-after-reconstruction-19".to_vec();
    let result: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect_capable",
            data_value!("/decorated-capable-next.bin", next.clone()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&result, &next, 1, next.len() as u64);
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/decorated-capable.bin")
            .await?,
        input
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let finished = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap()
        .oplog_index;
    for start in entity_starts(&oplog, PublicAgentEntityKind::Tool, "capable-streaming")
        .into_iter()
        .chain(entity_starts(
            &oplog,
            PublicAgentEntityKind::ToolMiddleware,
            "streaming-universal-pass-through",
        ))
    {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    Ok(())
}

// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use super::support::{
    CALLER_AGENT_TYPE, ProbeChain, RedactionEvidence, RustMiddleware, RustProviderFixture,
    StreamEvidence, ToolCallerFixture, assert_evidence, assert_one_terminal_before_finished,
    extracted_metadata, install_middleware_chain_from_source, native_deployment_state,
    native_streaming_definition, output_redaction_parameters,
};
use super::*;
use golem_test_framework::oplog::OplogView;
use test_r::test;

/// The universal pass-through middleware of the Rust middleware fixture.
const UNIVERSAL_MIDDLEWARE: &str = "streaming-universal-pass-through";
/// The native streaming tool that `native_streaming_definition` defines.
const NATIVE_STREAMING_TOOL: &str = "native-streaming";
/// The WASM file name of the output redaction middleware.
const REDACTION_WASM: &str = "golem_output_redaction_release";
/// The component name that the output redaction registrations record.
const REDACTION_RECORDED_NAME: &str = "golem:output-redaction";

/// The entity `Start`s of the native streaming leaf that the universal middleware wraps.
fn native_leaves_under_middleware(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    oplog
        .entity_starts_with_parent(
            PublicAgentEntityKind::Tool,
            NATIVE_STREAMING_TOOL,
            PublicAgentEntityKind::ToolMiddleware,
            UNIVERSAL_MIDDLEWARE,
        )
        .len()
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn universal_middleware_preserves_native_modes_effects_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let streaming = native_streaming_definition();
    let fixture = ToolCallerFixture::start(
        deps,
        last_unique_id,
        caller,
        TestExecutorOverrides {
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        },
    )
    .await?;
    let middleware = RustMiddleware::store(
        &fixture.executor,
        &fixture.context.default_environment_id,
        deps,
        "golem-it:tool-streaming-native-middleware-acceptance",
    )
    .await?;
    let mut deployment = native_deployment_state(
        fixture.context.account_id,
        CALLER_AGENT_TYPE,
        streaming,
        native_test_tool_metadata(),
    );
    middleware.install(
        &mut deployment,
        NATIVE_STREAMING_TOOL,
        &[UNIVERSAL_MIDDLEWARE],
    );
    fixture.deploy(deployment);
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "native-middleware-acceptance");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let helper_effects_before = executor.native_test_helper_effect_count();
    let evidence: Vec<String> = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "native_modes_stream_cancel_overlap",
            data_value!(),
        )
        .await?
        .into_typed()?;

    // Every native call mode works through the middleware, and the helper effect runs once.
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
    let native_leaves = native_leaves_under_middleware(&oplog);
    assert!(
        native_leaves >= 6,
        "every native call mode must enter through middleware"
    );

    // A completed replay repeats no native effect; the fresh call adds one leaf.
    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    let count: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "native_effect_count",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(count, "5");
    assert_eq!(executor.native_test_helper_effect_count(), helper_effects);

    let replayed_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        native_leaves_under_middleware(&replayed_oplog),
        native_leaves + 1
    );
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
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
            .await?;
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;
    let middleware_component = executor
        .component(&fixture.context.default_environment_id, REDACTION_WASM)
        .name("golem:output-redaction-acceptance")
        .store()
        .await?;
    let middleware_metadata = extracted_metadata(deps, REDACTION_WASM).await?;
    let redaction = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "output-redaction")
        .expect("output-redaction middleware metadata");
    let agent_type = AgentTypeName(CALLER_AGENT_TYPE.to_string());
    let mut deployment = fixture.provider_deployment();
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &ToolName::try_from("middleware-probe").unwrap(),
        middleware_component.id,
        middleware_component.revision,
        REDACTION_RECORDED_NAME,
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
        REDACTION_RECORDED_NAME,
        &middleware_metadata.tool_middlewares,
        vec![(
            redaction.name.as_str(),
            output_redaction_parameters(redaction, vec![], vec![("marker:", "[redacted]")]),
        )],
    );
    fixture.deploy(deployment);

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "output-redaction");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;

    // Structured output is redacted.
    let structured: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "middleware_probe_once",
            data_value!("visible-secret"),
        )
        .await?
        .into_typed()?;
    assert_eq!(structured, "leaf(visible-[redacted])");

    // A declared error keeps the redacted stream.
    let declared: RedactionEvidence = executor
        .invoke_and_await_agent(
            caller_component,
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

    // A stream failure keeps the redacted prefix and its failure terminal.
    let failed: RedactionEvidence = executor
        .invoke_and_await_agent(
            caller_component,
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

    // Only stdout is redacted when the tool writes both outputs.
    let dual: RedactionEvidence = executor
        .invoke_and_await_agent(
            caller_component,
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

    // A completed replay reconstructs the redacted output without rerunning a leaf.
    let before_replay = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let leaf_starts = before_replay
        .entity_starts(PublicAgentEntityKind::Tool, "streaming")
        .len();
    assert_eq!(leaf_starts, 3);
    executor.simulated_crash(&worker_id).await?;
    executor.resume(&worker_id, true).await?;
    let reconstructed: String = executor
        .invoke_and_await_agent(
            caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/redaction-replay-output"),
        )
        .await?
        .into_typed()?;
    assert_eq!(reconstructed.as_bytes(), b"[redacted]");
    let after_replay = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        after_replay
            .entity_starts(PublicAgentEntityKind::Tool, "streaming")
            .len(),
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
    let ProbeChain {
        fixture,
        middleware,
        mut deployment,
    } = ProbeChain::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
        &[UNIVERSAL_MIDDLEWARE],
    )
    .await?;
    middleware.install(
        &mut deployment,
        "capable-streaming",
        &[UNIVERSAL_MIDDLEWARE],
    );
    fixture.deploy(deployment);
    let executor = &fixture.executor;
    let caller_component = &fixture.caller;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-capable-stream");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;

    // The capable inner tool streams through the incapable outer middleware.
    let input = b"capable-inner-through-incapable-outer-37".to_vec();
    let result: StreamEvidence = executor
        .invoke_and_await_agent(
            caller_component,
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
            caller_component,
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

    // After reconstruction a fresh call streams, and the earlier output stays.
    executor.simulated_crash(&worker_id).await?;
    let next = b"fresh-after-reconstruction-19".to_vec();
    let result: StreamEvidence = executor
        .invoke_and_await_agent(
            caller_component,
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

    // Every leaf and middleware entity settles once before the last Finished.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let finished = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap();
    for start in oplog
        .entity_starts(PublicAgentEntityKind::Tool, "capable-streaming")
        .into_iter()
        .chain(oplog.entity_starts(PublicAgentEntityKind::ToolMiddleware, UNIVERSAL_MIDDLEWARE))
    {
        assert_one_terminal_before_finished(&oplog, start.oplog_index, finished);
    }
    Ok(())
}

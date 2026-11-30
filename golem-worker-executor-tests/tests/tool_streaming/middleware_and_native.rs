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

//! Tool middleware chains, dynamic MCP imports, typed tool streams and native tools, run through
//! the Rust provider and caller fixtures, live and across crashes and restarts.

use super::support::{
    ATTACHMENT_PRESSURE_TEST_PERMIT, ReorderedToolActivationService, StreamEvidence,
    assert_cancelled_open_call_history, describe_public_entry, empty_middleware_parameters,
    install_middleware_chain, install_middleware_chain_from_source, native_deployment_state,
    nearest_entity_body, parameterized_middleware_parameters, rust_provider_deployment,
    start_held_websocket_peer, start_with_agent_sockets, wait_for_active_tool_operations,
    wait_for_promise_checkpoint_to_await,
};
use super::*;
use test_r::{test, timeout};

#[derive(Debug, PartialEq, Eq, FromSchema)]
struct TypedOutputEvidence {
    label: String,
    ordinal: u32,
}

#[derive(Debug, PartialEq, Eq, FromSchema)]
struct TypedInputEvidence {
    label: String,
    ordinal: u32,
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn nested_guest_traps_isolate_children_and_settle_parent_descendants(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment.clone()),
            ..Default::default()
        }
        .with_agent_sockets(),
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
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to(&agent_type.0)
            .build();
    let definition = metadata
        .tool_middlewares
        .iter()
        .find(|d| d.name == "nested-trap-isolation")
        .unwrap();
    install_middleware_chain(
        &mut deployment,
        &agent_type,
        &ToolName::try_from("middleware-probe").unwrap(),
        &provider_component,
        &metadata.tool_middlewares,
        vec![(
            definition.name.as_str(),
            empty_middleware_parameters(definition),
        )],
    );
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let checkpoints = CrashCheckpointServer::start().await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "nested-trap-isolation");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints
                .agent_env("")
                .into_iter()
                .chain(promises.agent_env("PROVIDER"))
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let mut disposals = executor.probe_entity_store_disposal(&worker.agent_id);
    for mode in ["child-trap", "parent-trap", "child-trap"] {
        let call = executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "nested_trap_probe",
            data_value!(mode),
        );
        tokio::pin!(call);
        if mode == "parent-trap" {
            let admitted = tokio::select! {
                result = call.as_mut() => panic!("parent settled before descendants admitted: {result:?}"),
                checkpoint = promises.reach("parent-descendants-admitted") => checkpoint?,
            };
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, admitted.oplog_index).await?,
                    vec![],
                )
                .await?;
        }
        let result: String = tokio::time::timeout(Duration::from_secs(30), call)
            .await??
            .into_typed()?;
        assert_eq!(
            result,
            if mode == "parent-trap" {
                "parent-trap-handled"
            } else {
                "handled[leaf(healthy-first)|leaf(healthy-second)]"
            }
        );
        if let Some(active) = executor.active_entity_metadata(&worker.clone()).await {
            assert!(active.tool_operations.operations.is_empty());
            assert!(active.lane.holder.is_none());
            assert_eq!(active.lane.active_invocation_count, 0);
            assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
        }
    }
    executor.simulated_crash(&worker).await?;
    let fresh: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect_capable",
            data_value!("/nested-after-reconstruction", b"healthy".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh.completion, "ok");
    assert_eq!(fresh.output, b"healthy");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        !oplog
            .iter()
            .any(|e| matches!(e.entry, PublicOplogEntry::Error(_)))
    );
    let starts = oplog.iter().filter_map(|entry| {
        matches!(&entry.entry, PublicOplogEntry::Start(s) if s.function_name == "golem::entity::invoke")
            .then_some(entry.oplog_index)
    }).collect::<Vec<_>>();
    assert_eq!(
        starts.len(),
        12,
        "two handled child traps, one parent with two descendants, and one fresh call"
    );
    let mut destroyed = Vec::new();
    while let Ok(start) = disposals.try_recv() {
        destroyed.push(start);
    }
    let mut trapped = 0;
    for entry in &oplog {
        if let PublicOplogEntry::End(end) = &entry.entry
            && starts.contains(&end.start_index)
            && end.response.as_ref().is_some_and(|response| {
                PublicToolOperationTerminal::from_value(response.value()).is_ok_and(|terminal| {
                    terminal.body_execution == SerializableEntityBodyExecution::Trapped
                })
            })
        {
            trapped += 1;
            assert!(
                destroyed.contains(&end.start_index),
                "trapped Store context must be physically disposed before owner completion"
            );
        }
        if matches!(&entry.entry, PublicOplogEntry::Start(s) if s.function_name == "golem::entity::invoke")
        {
            assert_eq!(oplog.iter().filter(|e| matches!(&e.entry, PublicOplogEntry::End(end) if end.start_index == entry.oplog_index)
                || matches!(&e.entry, PublicOplogEntry::Cancelled(c) if c.start_index == entry.oplog_index)).count(), 1);
        }
    }
    assert_eq!(trapped, 3);
    drop(checkpoints);
    drop(promises);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn middleware_chain_dispatches_universal_monomorphic_and_typed_parameters_in_all_modes(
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let definition = |name: &str| {
        middleware_metadata
            .tool_middlewares
            .iter()
            .find(|definition| definition.name == name)
            .unwrap()
    };
    let universal = definition("streaming-universal-pass-through");
    let streaming_pass_through = definition("streaming-monomorphic-pass-through");
    let transform = definition("streaming-transform");
    let parameterized = definition("streaming-parameterized");
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    )
    .bound_to(agent_type.0.as_str())
    .build();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-chain-dispatch");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;

    let uninstalled: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_modes",
            data_value!("uninstalled"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        uninstalled,
        [
            "leaf(sync-uninstalled)",
            "fire-and-forget-admitted",
            "leaf(async-uninstalled)",
        ],
        "uploaded discoverable middleware metadata must not install itself"
    );

    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    )
    .bound_to(agent_type.0.as_str())
    .build();
    install_middleware_chain(
        &mut deployment,
        &agent_type,
        &tool_name,
        &middleware_component,
        &middleware_metadata.tool_middlewares,
        vec![
            (
                universal.name.as_str(),
                empty_middleware_parameters(universal),
            ),
            (
                transform.name.as_str(),
                empty_middleware_parameters(transform),
            ),
            (
                parameterized.name.as_str(),
                parameterized_middleware_parameters(parameterized),
            ),
        ],
    );
    let streaming_tool_name = ToolName::try_from("streaming").unwrap();
    install_middleware_chain(
        &mut deployment,
        &agent_type,
        &streaming_tool_name,
        &middleware_component,
        &middleware_metadata.tool_middlewares,
        vec![
            (
                universal.name.as_str(),
                empty_middleware_parameters(universal),
            ),
            (
                streaming_pass_through.name.as_str(),
                empty_middleware_parameters(streaming_pass_through),
            ),
        ],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    executor.simulated_crash(&worker_id).await?;

    let results: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_modes",
            data_value!("dispatch"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        results,
        [
            "transform-out(leaf(typed-prefix[first,second](transform-in(sync-dispatch))))",
            "fire-and-forget-admitted",
            "transform-out(leaf(typed-prefix[first,second](transform-in(async-dispatch))))",
        ]
    );
    let stream_input = b"middleware-byte-stream-parity".to_vec();
    let streamed: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect",
            data_value!("marker-echo", stream_input.clone(), 5_u32),
        )
        .await?
        .into_typed()?;
    let mut expected_output = b"marker:".to_vec();
    expected_output.extend_from_slice(&stream_input);
    assert_eq!(streamed.output, expected_output);
    assert_eq!(streamed.chunks_read, stream_input.len().div_ceil(5) as u32);
    assert_eq!(streamed.bytes_read, stream_input.len() as u64);
    assert!(!streamed.output_closed);
    assert_eq!(streamed.completion, "ok");

    let starts_before_terminal_rows = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::entity::invoke"
            )
        })
        .count();
    let terminal_rows: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "rust_provider_terminal_rows",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(terminal_rows.len(), 8);
    assert_eq!(&terminal_rows[..2], ["marker:", "finished"]);
    assert!(terminal_rows[2].contains("Declared"), "{terminal_rows:?}");
    assert_eq!(
        &terminal_rows[3..7],
        ["marker:", "stream producer failed", "false", "marker:"]
    );
    // Reading the marker does not order provider finish against reader drop.
    // Either terminal may win while the structured result still succeeds.
    assert!(
        matches!(terminal_rows[7].as_str(), "false" | "true"),
        "{terminal_rows:?}"
    );
    let starts_after_terminal_rows = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::entity::invoke"
            )
        })
        .count();
    assert_eq!(
        starts_after_terminal_rows - starts_before_terminal_rows,
        9,
        "three provider calls through two middleware layers must each execute exactly once"
    );
    if let Some(active) = executor.active_entity_metadata(&worker_id.clone()).await {
        assert!(active.tool_operations.operations.is_empty());
    }

    let short_circuit = definition("streaming-short-circuit");
    let mut redeployed = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools,
    )
    .bound_to(agent_type.0.as_str())
    .build();
    install_middleware_chain(
        &mut redeployed,
        &agent_type,
        &tool_name,
        &middleware_component,
        &middleware_metadata.tool_middlewares,
        vec![(
            short_circuit.name.as_str(),
            empty_middleware_parameters(short_circuit),
        )],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(redeployed),
    );
    executor.simulated_crash(&worker_id).await?;
    let after_redeployment: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_modes",
            data_value!("redeployed"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        after_redeployment,
        [
            "short(sync-redeployed)",
            "fire-and-forget-admitted",
            "short(async-redeployed)",
        ]
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn dynamic_mcp_uses_effective_middleware_metadata_and_replays_pinned_host_leaf_offline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use serde_json::{Value, json};
    use std::sync::Mutex;

    let requests = Arc::new(Mutex::new(Vec::<(Value, String)>::new()));
    let (pending_started, mut pending_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let handler = post({
        let requests = requests.clone();
        move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            let pending_started = pending_started.clone();
            async move {
                assert_eq!(body["method"], "tools/call");
                assert_eq!(body["params"]["name"], "upstream-probe");
                let value = body["params"]["arguments"]["value"]
                    .as_str()
                    .expect("projected string argument");
                let key = headers["idempotency-key"].to_str().unwrap().to_string();
                requests.lock().unwrap().push((body.clone(), key));
                if value.ends_with("-pending") {
                    pending_started.send(()).unwrap();
                    std::future::pending::<()>().await;
                }
                axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {
                        "content": [{"type": "text", "text": format!("stdout:{value}")}],
                        "structuredContent": {"evidence": format!("leaf({value})")}
                    }
                }))
            }
        }
    });
    let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", handler))
            .await
            .unwrap();
    }));

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-mcp")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let transform = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-transform-input")
        .unwrap();
    let fanout = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-mcp-fanout")
        .unwrap();
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    )
    .bound_to(agent_type.0.as_str())
    .build();
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(
            transform.name.as_str(),
            empty_middleware_parameters(transform),
        )],
    );
    deployment.registered_tools.clear();
    deployment.tool_bindings.clear();
    deployment.tool_middleware_chains.clear();
    deployment.mcp_imports = vec![McpImport {
        url: format!("http://127.0.0.1:{port}/mcp"),
        auth: None,
        security_scheme: None,
        prefix: None,
        include: None,
        exclude: None,
        version: None,
    }];
    deployment.tool_middleware_configuration.universal = vec![ToolMiddlewareInstallation {
        name: ToolMiddlewareName::try_from(transform.name.as_str()).unwrap(),
        version: Some(transform.version.clone()),
        parameters: NormalizedJsonValue::new(json!({})),
        account: None,
        secret_keys_readable: None,
        secret_keys_revealable: None,
        filesystem_access: ToolFilesystemAccess::Unset,
    }];
    deployment
        .tool_middleware_configuration
        .universal
        .push(ToolMiddlewareInstallation {
            name: ToolMiddlewareName::try_from(fanout.name.as_str()).unwrap(),
            version: Some(fanout.version.clone()),
            parameters: NormalizedJsonValue::new(json!({})),
            account: None,
            secret_keys_readable: None,
            secret_keys_revealable: None,
            filesystem_access: ToolFilesystemAccess::Unset,
        });
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let source = McpImportSource {
        environment_id: context.default_environment_id,
        deployment_revision: 1_u64.try_into().unwrap(),
        import_index: 0,
        upstream_tool_name: String::new(),
    };
    let projected = ProjectedTool::new(
        &json!({
            "name": "upstream-probe",
            "inputSchema": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"],
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {"evidence": {"type": "string"}},
                "required": ["evidence"],
                "additionalProperties": false
            }
        }),
        tool_name.as_str(),
        Limits::default(),
    )
    .map_err(anyhow::Error::msg)?;
    environment_state.set_mcp_observation(
        source.clone(),
        Ok(McpImportObservation {
            source: source.clone(),
            protocol_version: golem_mcp_import::transport::PROTOCOL_VERSION.to_string(),
            tools: vec![projected],
            diagnostics: Vec::new(),
        }),
    );
    let mut credential_source = source;
    credential_source.upstream_tool_name = "upstream-probe".to_string();
    environment_state.set_mcp_credential(
        credential_source,
        golem_service_base::clients::registry::McpRuntimeCredential {
            credential: None,
            oauth_grant_generation: None,
        },
    );

    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "dynamic-mcp-middleware");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints.agent_env("MIDDLEWARE"),
            Vec::new(),
        )
        .await?;
    let call_executor = executor.clone();
    let call_component = caller_component.clone();
    let call_agent = agent_id.clone();
    let call = tokio::spawn(async move {
        call_executor
            .invoke_and_await_agent(
                &call_component,
                &call_agent,
                "dynamic_mcp_chain_probe",
                data_value!("acceptance"),
            )
            .await?
            .into_typed::<Vec<String>>()
    });
    let checkpoint = checkpoints.reach("mcp-pending-admitted").await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        pending_started_rx.recv(),
    )
    .await?
    .expect("pending MCP request was observed");
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&worker_id, checkpoint.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    let result = call.await??;
    assert_eq!(
        result,
        [
            "leaf(middleware(acceptance)-second)",
            "stdout:middleware(acceptance)-second"
        ],
        "the projected MCP contract must traverse both middleware layers"
    );
    let observed = requests.lock().unwrap().clone();
    assert_eq!(observed.len(), 3);
    assert_eq!(
        observed
            .iter()
            .map(|(request, _)| request["params"]["arguments"]["value"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "middleware(acceptance)-first",
            "middleware(acceptance)-second",
            "middleware(acceptance)-pending"
        ]
    );
    assert_eq!(
        observed
            .iter()
            .map(|(_, key)| key)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3,
        "each underlying start needs a distinct idempotency key"
    );

    drop(server);
    environment_state.clear_mcp_observations();
    environment_state.clear_mcp_credentials();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        None,
    );
    executor.simulated_crash(&worker_id).await?;
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let _: String = executor
        .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(
        requests.lock().unwrap().len(),
        3,
        "completed Host-leaf replay repeated the MCP effect"
    );
    assert_eq!(environment_state.mcp_observation_requests().len(), 1);
    assert_eq!(environment_state.mcp_credential_requests().len(), 3);

    drop(checkpoints);

    Ok(())
}

/// A middleware starts an MCP tool invocation and cancels it while the upstream server holds its
/// `tools/call`. The entity body records `Cancelled` after the body's records. Each of two
/// executor restarts replays the cancelled body, which claims its records before the abort,
/// without calling the server again, and a fresh invocation then runs live and settles.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn cancelled_tool_body_with_in_flight_mcp_call_recovers_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_cancelled_mcp_body_probe(
        last_unique_id,
        deps,
        provider,
        caller,
        CancelledMcpBodyRecovery::Restart,
    )
    .await
}

/// The live run of `cancelled_tool_body_with_in_flight_mcp_call_recovers_after_restart` is
/// reverted to the cut after the middleware observed its checkpoint promise and before the
/// in-flight MCP call's `End` and the body's `Cancelled`. Such a cut uses ordinary
/// incomplete-call recovery: the resumed middleware cancels the incomplete MCP body live, and the
/// body must end with `Cancelled` and the invocation must complete, as in the live run.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn reverted_cancelled_mcp_body_completes_the_retained_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_cancelled_mcp_body_probe(
        last_unique_id,
        deps,
        provider,
        caller,
        CancelledMcpBodyRecovery::RevertBeforeCancellation,
    )
    .await
}

/// How the agent of `run_cancelled_mcp_body_probe` continues after its live run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelledMcpBodyRecovery {
    /// Two executor restarts replay the complete history.
    Restart,
    /// A revert to the cut before the body's cancellation, then one executor restart.
    RevertBeforeCancellation,
}

async fn run_cancelled_mcp_body_probe(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    recovery: CancelledMcpBodyRecovery,
) -> anyhow::Result<()> {
    use serde_json::{Value, json};
    use std::sync::Mutex;

    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let (pending_started, mut pending_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let handler = post({
        let requests = requests.clone();
        move |axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            let pending_started = pending_started.clone();
            async move {
                assert_eq!(body["method"], "tools/call");
                let value = body["params"]["arguments"]["value"]
                    .as_str()
                    .expect("projected string argument")
                    .to_string();
                let first_pending = {
                    let mut requests = requests.lock().unwrap();
                    let first_pending = value.ends_with("-pending")
                        && !requests.iter().any(|seen| seen.ends_with("-pending"));
                    requests.push(value.clone());
                    first_pending
                };
                // Only the first pending call is held, so a repeated call is counted instead
                // of hanging the test.
                if first_pending {
                    pending_started.send(()).unwrap();
                    std::future::pending::<()>().await;
                }
                axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {
                        "content": [{"type": "text", "text": format!("stdout:{value}")}],
                        "structuredContent": {"evidence": format!("leaf({value})")}
                    }
                }))
            }
        }
    });
    let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", handler))
            .await
            .unwrap();
    }));
    let expected_requests = [
        "middleware(cancelled)-first",
        "middleware(cancelled)-second",
        "middleware(cancelled)-pending",
    ];

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-cancelled-mcp")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let transform = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-transform-input")
        .unwrap();
    let fanout = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-mcp-fanout")
        .unwrap();
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    )
    .bound_to(agent_type.0.as_str())
    .build();
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(
            transform.name.as_str(),
            empty_middleware_parameters(transform),
        )],
    );
    deployment.registered_tools.clear();
    deployment.tool_bindings.clear();
    deployment.tool_middleware_chains.clear();
    deployment.mcp_imports = vec![McpImport {
        url: format!("http://127.0.0.1:{port}/mcp"),
        auth: None,
        security_scheme: None,
        prefix: None,
        include: None,
        exclude: None,
        version: None,
    }];
    deployment.tool_middleware_configuration.universal = [transform, fanout]
        .into_iter()
        .map(|definition| ToolMiddlewareInstallation {
            name: ToolMiddlewareName::try_from(definition.name.as_str()).unwrap(),
            version: Some(definition.version.clone()),
            parameters: NormalizedJsonValue::new(json!({})),
            account: None,
            secret_keys_readable: None,
            secret_keys_revealable: None,
            filesystem_access: ToolFilesystemAccess::Unset,
        })
        .collect();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let source = McpImportSource {
        environment_id: context.default_environment_id,
        deployment_revision: 1_u64.try_into().unwrap(),
        import_index: 0,
        upstream_tool_name: String::new(),
    };
    let projected = ProjectedTool::new(
        &json!({
            "name": "upstream-probe",
            "inputSchema": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"],
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {"evidence": {"type": "string"}},
                "required": ["evidence"],
                "additionalProperties": false
            }
        }),
        tool_name.as_str(),
        Limits::default(),
    )
    .map_err(anyhow::Error::msg)?;
    environment_state.set_mcp_observation(
        source.clone(),
        Ok(McpImportObservation {
            source: source.clone(),
            protocol_version: golem_mcp_import::transport::PROTOCOL_VERSION.to_string(),
            tools: vec![projected],
            diagnostics: Vec::new(),
        }),
    );
    let mut credential_source = source;
    credential_source.upstream_tool_name = "upstream-probe".to_string();
    environment_state.set_mcp_credential(
        credential_source,
        golem_service_base::clients::registry::McpRuntimeCredential {
            credential: None,
            oauth_grant_generation: None,
        },
    );

    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "cancelled-mcp-body");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints.agent_env("MIDDLEWARE"),
            Vec::new(),
        )
        .await?;
    let call_executor = executor.clone();
    let call_component = caller_component.clone();
    let call_agent = agent_id.clone();
    let call = tokio::spawn(async move {
        call_executor
            .invoke_and_await_agent(
                &call_component,
                &call_agent,
                "dynamic_mcp_chain_probe",
                data_value!("cancelled"),
            )
            .await?
            .into_typed::<Vec<String>>()
    });
    // The middleware cancels the pending tool invocation when this checkpoint's promise
    // completes, and the server holds its `tools/call` until then.
    let checkpoint = checkpoints.reach("mcp-pending-admitted").await?;
    tokio::time::timeout(Duration::from_secs(30), pending_started_rx.recv())
        .await?
        .expect("the pending MCP request reached the server");
    executor
        .complete_promise(
            &worker_id.environment_id,
            &executor
                .promise_id(&worker_id, checkpoint.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    let result = call.await??;
    assert_eq!(
        result,
        [
            "leaf(middleware(cancelled)-second)",
            "stdout:middleware(cancelled)-second"
        ],
        "the middleware returns the completed underlying call"
    );

    assert_eq!(*requests.lock().unwrap(), expected_requests);
    let live = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_cancelled_mcp_body_history(&live);

    if recovery == CancelledMcpBodyRecovery::RevertBeforeCancellation {
        use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};

        for entry in &live {
            eprintln!(
                "CANCELLED_MCP_BODY_RECORDED {} {}",
                entry.oplog_index,
                describe_public_entry(&entry.entry)
            );
        }
        let cut = cancelled_mcp_body_cut(&live);
        eprintln!("CANCELLED_MCP_BODY_CUT {cut}");
        executor
            .revert(
                &worker_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: cut,
                }),
            )
            .await?;
        drop(executor);
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let probe: String = executor
            .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(probe, "replayed");
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        for entry in oplog.iter().filter(|entry| entry.oplog_index > cut) {
            eprintln!(
                "CANCELLED_MCP_BODY_RESUMED {} {}",
                entry.oplog_index,
                describe_public_entry(&entry.entry)
            );
        }
        assert_eq!(
            *requests.lock().unwrap(),
            expected_requests,
            "the resumed middleware called the MCP server again"
        );
        let retained = retained_after_revert(&oplog, cut);
        assert_reverted_cancelled_mcp_body_history(&retained);

        // The history that the resumed agent wrote replays too.
        drop(executor);
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let probe: String = executor
            .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(probe, "replayed");
        let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(
            replayed[..oplog.len()]
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            oplog
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            "the replay kept the resumed history"
        );
        assert_eq!(
            *requests.lock().unwrap(),
            expected_requests,
            "replaying the resumed history called the MCP server again"
        );
        assert_reverted_cancelled_mcp_body_history(&retained_after_revert(&replayed, cut));
        drop(executor);
        drop(server);
        drop(checkpoints);
        return Ok(());
    }

    let mut executor = executor;
    let mut history = live;
    for restart in 1..=2 {
        drop(executor);
        executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let probe: String = executor
            .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(probe, "replayed");
        let fresh = history.len();
        // The next invocation starts only after the fresh one settled, so once a second probe
        // returns, the fresh invocation's `AgentInvocationSettled` is in the oplog.
        let next: String = executor
            .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(next, "replayed");
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert!(
            fresh_invocation_settled(&oplog[fresh..]).is_some(),
            "the fresh invocation settled before the next one started (restart {restart})"
        );
        assert_eq!(
            *requests.lock().unwrap(),
            expected_requests,
            "replaying the cancelled body called the MCP server again (restart {restart})"
        );
        assert_eq!(
            oplog[..fresh]
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            history
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            "the replay kept the recorded history (restart {restart})"
        );
        let settled = fresh_invocation_settled(&oplog[fresh..]).unwrap();
        assert!(
            !oplog.iter().any(|entry| entry.oplog_index > settled
                && matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(_)
                        | PublicOplogEntry::End(_)
                        | PublicOplogEntry::Cancelled(_)
                )),
            "no positional entry follows the fresh invocation's settlement at {settled} \
             (restart {restart})"
        );
        assert_cancelled_mcp_body_history(&oplog);
        history = oplog;
    }

    drop(executor);
    drop(server);
    drop(checkpoints);
    Ok(())
}

/// The last index that a revert of the cancelled-MCP-body history retains: the last
/// `CompletionDelivered` before the in-flight MCP call's `End` and the entity body's `Cancelled`.
/// The middleware's checkpoint promise is the last completion it observes before it cancels.
fn cancelled_mcp_body_cut(oplog: &[PublicOplogEntryWithIndex]) -> OplogIndex {
    let body = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancelled) => Some(cancelled.start_index),
            _ => None,
        })
        .expect("the entity body is cancelled");
    let in_flight = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::tool::mcp::call"
                    && start.parent_start_index == Some(body) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("an MCP call is in flight under the cancelled body");
    let first_terminal = oplog
        .iter()
        .find(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.start_index == in_flight,
            PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == body,
            _ => false,
        })
        .map(|entry| entry.oplog_index)
        .expect("the in-flight call or the body has a terminal");
    oplog
        .iter()
        .filter(|entry| {
            entry.oplog_index < first_terminal
                && matches!(entry.entry, PublicOplogEntry::CompletionDelivered(_))
        })
        .map(|entry| entry.oplog_index)
        .next_back()
        .expect("the middleware observed its checkpoint promise before the cancellation")
}

/// The entries of `oplog` that one revert to `cut` retains: the prefix up to `cut` and every
/// entry after the `Revert` entry.
fn retained_after_revert(
    oplog: &[PublicOplogEntryWithIndex],
    cut: OplogIndex,
) -> Vec<PublicOplogEntryWithIndex> {
    let revert = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::Revert(_)))
        .map(|entry| entry.oplog_index)
        .expect("the oplog records the revert");
    oplog
        .iter()
        .filter(|entry| entry.oplog_index <= cut || entry.oplog_index > revert)
        .cloned()
        .collect()
}

/// Checks the retained history of `reverted_cancelled_mcp_body_completes_the_retained_invocation`:
/// the entity body is cancelled once; the MCP call that was in flight under it, whose `End` the
/// revert removed, gets no new terminal (it is a `LeaveIncompleteOnDrop` call of a cancelled body);
/// every other `Start` has a terminal; every invocation finishes once.
fn assert_reverted_cancelled_mcp_body_history(oplog: &[PublicOplogEntryWithIndex]) {
    let terminals = |start: OplogIndex| {
        oplog
            .iter()
            .filter(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.start_index == start,
                PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == start,
                _ => false,
            })
            .count()
    };
    let cancelled = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancelled) => Some(cancelled.start_index),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cancelled.len(),
        1,
        "one entity body is cancelled: {cancelled:?}"
    );
    let body = cancelled[0];
    let in_flight = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::tool::mcp::call"
                    && start.parent_start_index == Some(body) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        in_flight.len(),
        1,
        "one MCP call was in flight under the cancelled body"
    );
    assert!(
        terminals(in_flight[0]) <= 1,
        "the in-flight MCP call has at most one terminal"
    );
    for entry in oplog {
        if let PublicOplogEntry::Start(start) = &entry.entry
            && entry.oplog_index != in_flight[0]
        {
            assert_eq!(
                terminals(entry.oplog_index),
                1,
                "the Start of {} at {} has one terminal",
                start.function_name,
                entry.oplog_index
            );
        }
    }
    let mut finished = BTreeMap::new();
    for entry in oplog {
        if let PublicOplogEntry::AgentInvocationFinished(params) = &entry.entry {
            *finished.entry(params.invocation_id).or_insert(0) += 1;
        }
    }
    assert!(
        finished.values().all(|count| *count == 1),
        "every invocation finishes once: {finished:?}"
    );
}

/// The `AgentInvocationSettled` of the first invocation that starts in `entries`.
fn fresh_invocation_settled(entries: &[PublicOplogEntryWithIndex]) -> Option<OplogIndex> {
    let invocation_id = entries.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
            PublicAgentInvocation::AgentMethodInvocation(method) => Some(method.invocation_id),
            _ => None,
        },
        _ => None,
    })?;
    entries.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::AgentInvocationSettled(settled)
            if settled.invocation_id == invocation_id =>
        {
            Some(entry.oplog_index)
        }
        _ => None,
    })
}

/// Checks the settled history of `cancelled_tool_body_with_in_flight_mcp_call_recovers_after_restart`:
/// one entity body is cancelled, once; the MCP call that was in flight under it has one terminal,
/// an `End`; every `Start` has a terminal; every invocation finishes once.
fn assert_cancelled_mcp_body_history(oplog: &[PublicOplogEntryWithIndex]) {
    let terminals = |start: OplogIndex| {
        oplog
            .iter()
            .filter(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.start_index == start,
                PublicOplogEntry::Cancelled(cancelled) => cancelled.start_index == start,
                _ => false,
            })
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    let function_at = |index: OplogIndex| {
        oplog.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if entry.oplog_index == index => {
                Some(start.function_name.clone())
            }
            _ => None,
        })
    };
    let cancelled = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancelled) => Some(cancelled.start_index),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cancelled.len(),
        1,
        "one entity body is cancelled: {cancelled:?}"
    );
    let body = cancelled[0];
    assert_eq!(
        function_at(body).as_deref(),
        Some("golem::entity::invoke"),
        "the cancelled Start at {body} is an entity body"
    );
    assert_eq!(
        terminals(body).len(),
        1,
        "the cancelled body has one terminal"
    );

    let mcp_calls = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == "golem::tool::mcp::call" => {
                Some((entry.oplog_index, start.parent_start_index))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        mcp_calls.len(),
        3,
        "each MCP call starts once: {mcp_calls:?}"
    );
    let in_flight = mcp_calls
        .iter()
        .filter(|(_, parent)| *parent == Some(body))
        .map(|(index, _)| *index)
        .collect::<Vec<_>>();
    assert_eq!(
        in_flight.len(),
        1,
        "one MCP call was in flight under the cancelled body: {mcp_calls:?}"
    );
    let in_flight_terminals = terminals(in_flight[0]);
    assert!(
        matches!(
            in_flight_terminals.as_slice(),
            [terminal] if oplog.iter().any(|entry| entry.oplog_index == *terminal
                && matches!(entry.entry, PublicOplogEntry::End(_)))
        ),
        "the native MCP body closes its in-flight call with one End: {in_flight_terminals:?}"
    );

    for entry in oplog {
        if let PublicOplogEntry::Start(start) = &entry.entry {
            let index = entry.oplog_index;
            assert!(
                !terminals(index).is_empty(),
                "the Start of {} at {index} has no terminal",
                start.function_name
            );
        }
    }

    let mut finished = BTreeMap::new();
    for entry in oplog {
        if let PublicOplogEntry::AgentInvocationFinished(params) = &entry.entry {
            *finished.entry(params.invocation_id).or_insert(0) += 1;
        }
    }
    assert!(
        finished.values().all(|count| *count == 1),
        "every invocation finishes once: {finished:?}"
    );
}

/// A Wasm tool body connects a WebSocket, keeps a `receive` in flight, pauses at a promise
/// checkpoint, and is cancelled by its caller while the receive is open, so the receive's
/// `LeaveIncompleteOnDrop` `Start` stays without a terminal under the body's `Cancelled`. After the
/// cancelled result, the caller makes a receive of its own on a second connection.
///
/// After a restart, the replayed body's receive is held before its claim. The body must not be
/// aborted while that receive is unclaimed, so the caller, whose own receive follows the cancelled
/// result, must not claim its receive while the body's receive is held. Nothing observable marks
/// the moment replay commits the body's `Cancelled` while the body waits, so the test checks this
/// absence over a bounded window; a body aborted at its `Cancelled` lets the caller claim its
/// receive within it. The hold is what makes such an abort precede the receive's claim: a receive
/// released at once usually claims its `Start` before replay commits the `Cancelled`. An abort that
/// precedes the claim also fails the body-end check, which refuses a cancelled body that left a
/// recorded call unclaimed. Once released, the body's receive is claimed and neither repairs nor
/// connects again, and the caller continues. A second restart replays the settled history. A fresh
/// invocation runs live and settles after each restart.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn cancelled_wasm_tool_body_with_an_open_websocket_receive_recovers_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (peer_port, peer_connections, peer) = start_held_websocket_peer().await;
    let expected_connections =
        BTreeMap::from([("/hold".to_string(), 1), ("/marker".to_string(), 1)]);
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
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
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!("ToolStreamingCaller", "cancelled-open-receive");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain([("WEBSOCKET_HOLD_PORT".to_string(), peer_port.to_string())])
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let call_executor = executor.clone();
    let call_component = caller_component.clone();
    let call_agent = agent_id.clone();
    let call = tokio::spawn(async move {
        call_executor
            .invoke_and_await_agent(
                &call_component,
                &call_agent,
                "cancel_run_then_receive",
                data_value!(
                    "open-receive-wait",
                    format!("ws://127.0.0.1:{peer_port}/marker")
                ),
            )
            .await?
            .into_typed::<String>()
    });

    let checkpoint = checkpoints.reach("open-call-held").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker_id.agent_id, &checkpoint).await?;
    let at_checkpoint = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let open_calls = at_checkpoint
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem:websocket/client::receive"
                    && !at_checkpoint.iter().any(|terminal| match &terminal.entry {
                        PublicOplogEntry::End(end) => end.start_index == entry.oplog_index,
                        PublicOplogEntry::Cancelled(cancelled) => {
                            cancelled.start_index == entry.oplog_index
                        }
                        _ => false,
                    }) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [open_call] = open_calls.as_slice() else {
        anyhow::bail!("expected one WebSocket receive in flight: {open_calls:?}");
    };
    let open_call = *open_call;
    let body = nearest_entity_body(&at_checkpoint, checkpoint.oplog_index)
        .expect("the checkpoint runs in the tool body");
    assert_eq!(
        nearest_entity_body(&at_checkpoint, open_call),
        Some(body),
        "the open receive at {open_call} runs under the tool body at {body}"
    );
    executor
        .complete_promise(
            &worker_id.environment_id,
            &executor
                .promise_id(&worker_id, checkpoint.oplog_index)
                .await?,
            vec![],
        )
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(60), call).await???;
    assert_eq!(result, "open-call-held:Err(ToolRpcError::Cancelled):None");

    let live = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_cancelled_open_call_history(&live, body, open_call);
    let body_cancelled = live
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == body => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .unwrap();
    let caller_receive = live
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem:websocket/client::receive-with-timeout" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the caller's receive is recorded");
    assert!(
        open_call < body_cancelled && body_cancelled < caller_receive,
        "the caller's receive at {caller_receive} follows the body's Cancelled at \
         {body_cancelled}, which follows the body's open receive at {open_call}"
    );
    assert_eq!(*peer_connections.lock().unwrap(), expected_connections);

    let mut executor = executor;
    let mut history = live;
    for restart in 1..=2 {
        drop(executor);
        executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let mut gates = (restart == 1).then(|| {
            (
                executor.gate_next_replay_access_admission(
                    &worker_id.agent_id,
                    "client::receive",
                    ReplayAdmissionStage::BeforeScope,
                ),
                executor.gate_next_replay_access_admission(
                    &worker_id.agent_id,
                    "client::receive-with-timeout",
                    ReplayAdmissionStage::AfterStart,
                ),
            )
        });
        let mut probe = executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "replay_probe",
            data_value!(),
        );
        if let Some((body_receive, caller_receive)) = gates.as_mut() {
            tokio::select! {
                entered = tokio::time::timeout(Duration::from_secs(30), body_receive.entered()) => {
                    entered.map_err(|_| {
                        anyhow::anyhow!("the replayed body did not reach its receive")
                    })?;
                }
                result = &mut probe => anyhow::bail!(
                    "the fresh invocation ended before the replayed body reached its receive: \
                     {result:?}"
                ),
            }
            tokio::select! {
                entered = tokio::time::timeout(Duration::from_secs(5), caller_receive.entered()) => {
                    if entered.is_ok() {
                        anyhow::bail!(
                            "the replayed caller claimed its receive, which follows the body's \
                             Cancelled, before the body claimed its in-flight receive"
                        );
                    }
                }
                result = &mut probe => anyhow::bail!(
                    "the fresh invocation ended while the body's in-flight receive was held: \
                     {result:?}"
                ),
            }
            body_receive.release();
            tokio::select! {
                entered = tokio::time::timeout(Duration::from_secs(30), caller_receive.entered()) => {
                    entered.map_err(|_| {
                        anyhow::anyhow!(
                            "the replayed caller did not claim its receive after the body's \
                             receive was released"
                        )
                    })?;
                }
                result = &mut probe => anyhow::bail!(
                    "the fresh invocation ended before the replayed caller claimed its receive: \
                     {result:?}"
                ),
            }
            caller_receive.release();
        }
        let probe: String = tokio::time::timeout(Duration::from_secs(60), probe)
            .await
            .map_err(|_| {
                anyhow::anyhow!("the fresh invocation did not complete (restart {restart})")
            })??
            .into_typed()?;
        assert_eq!(probe, "replayed");
        let fresh = history.len();
        // The next invocation starts only after the fresh one settled, so once a second probe
        // returns, the fresh invocation's `AgentInvocationSettled` is in the oplog.
        let next: String = executor
            .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
            .await?
            .into_typed()?;
        assert_eq!(next, "replayed");
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert!(
            fresh_invocation_settled(&oplog[fresh..]).is_some(),
            "the fresh invocation settled before the next one started (restart {restart})"
        );
        assert_eq!(
            *peer_connections.lock().unwrap(),
            expected_connections,
            "replaying the cancelled body connected again (restart {restart})"
        );
        assert_eq!(
            oplog[..fresh]
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            history
                .iter()
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>(),
            "the replay kept the recorded history (restart {restart})"
        );
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_))),
            "the replay recorded no error (restart {restart})"
        );
        let settled = fresh_invocation_settled(&oplog[fresh..]).unwrap();
        assert!(
            !oplog.iter().any(|entry| entry.oplog_index > settled
                && matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(_)
                        | PublicOplogEntry::End(_)
                        | PublicOplogEntry::Cancelled(_)
                )),
            "no positional entry follows the fresh invocation's settlement at {settled} \
             (restart {restart})"
        );
        assert_cancelled_open_call_history(&oplog, body, open_call);
        history = oplog;
    }

    drop(executor);
    drop(peer);
    drop(checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn dynamic_mcp_executes_genuine_monomorphic_middleware_and_replays_offline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use serde_json::{Value, json};
    use std::sync::Mutex;

    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let handler = post({
        let requests = requests.clone();
        move |axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            async move {
                assert_eq!(body["method"], "tools/call");
                let value = body["params"]["arguments"]["value"]
                    .as_str()
                    .expect("projected string argument");
                requests.lock().unwrap().push(body.clone());
                axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {
                        "content": [{"type": "text", "text": format!("stdout:{value}")}],
                        "structuredContent": {"evidence": format!("leaf({value})")}
                    }
                }))
            }
        }
    });
    let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", handler))
            .await
            .unwrap();
    }));

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-monomorphic-mcp")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let projection = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-monomorphic-mcp-projection")
        .expect("monomorphic MCP middleware export");
    assert!(matches!(
        projection.scope,
        ToolMiddlewareScope::Monomorphic(_)
    ));

    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    )
    .bound_to(agent_type.0.as_str())
    .build();
    deployment.registered_tool_middlewares.insert(
        ToolMiddlewareName::try_from(projection.name.as_str()).unwrap(),
        RegisteredToolMiddleware {
            deployment_revision: deployment.deployment_revision,
            release_id: None,
            definition: projection.clone(),
            provision: ToolProvisionConfig::default(),
            source: ToolMiddlewareSource::Component {
                component_id: middleware_component.id,
                component_revision: middleware_component.revision,
                component_name: ComponentName(
                    "golem-it:tool-streaming-rust-middleware".to_string(),
                ),
            },
            owner_account_id: context.account_id,
            owner_account_email: AccountEmail::new("middleware@golem"),
            metadata_version: "0.1.0".to_string(),
            metadata_digest: Default::default(),
        },
    );
    deployment.registered_tools.clear();
    deployment.tool_bindings.clear();
    deployment.tool_middleware_chains.clear();
    deployment.mcp_imports = vec![McpImport {
        url: format!("http://127.0.0.1:{port}/mcp"),
        auth: None,
        security_scheme: None,
        prefix: None,
        include: None,
        exclude: None,
        version: None,
    }];
    deployment
        .tool_middleware_configuration
        .agent_bindings
        .entry(agent_type.clone())
        .or_default()
        .insert(
            tool_name.clone(),
            ToolBindingInput {
                version: None,
                parameters: NormalizedJsonValue::new(json!({})),
                account: None,
                config_keys_readable: ConfigKeyScope::All,
                secret_keys_readable: SecretKeyScope::All,
                secret_keys_revealable: SecretKeyScope::All,
                filesystem_access: ToolFilesystemAccess::Unset,
                middleware: Some(vec![ToolMiddlewareInstallation {
                    name: ToolMiddlewareName::try_from(projection.name.as_str()).unwrap(),
                    version: Some(projection.version.clone()),
                    parameters: NormalizedJsonValue::new(json!({})),
                    account: None,
                    secret_keys_readable: None,
                    secret_keys_revealable: None,
                    filesystem_access: ToolFilesystemAccess::Unset,
                }]),
                middleware_merge_mode: None,
            },
        );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let source = McpImportSource {
        environment_id: context.default_environment_id,
        deployment_revision: 1_u64.try_into().unwrap(),
        import_index: 0,
        upstream_tool_name: String::new(),
    };
    let projected = ProjectedTool::new(
        &json!({
            "name": "upstream-probe",
            "inputSchema": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"],
                "additionalProperties": false
            },
            "outputSchema": {
                "type": "object",
                "properties": {"evidence": {"type": "string"}},
                "required": ["evidence"],
                "additionalProperties": false
            }
        }),
        tool_name.as_str(),
        Limits::default(),
    )
    .map_err(anyhow::Error::msg)?;
    environment_state.set_mcp_observation(
        source.clone(),
        Ok(McpImportObservation {
            source: source.clone(),
            protocol_version: golem_mcp_import::transport::PROTOCOL_VERSION.to_string(),
            tools: vec![projected],
            diagnostics: Vec::new(),
        }),
    );
    let mut credential_source = source;
    credential_source.upstream_tool_name = "upstream-probe".to_string();
    environment_state.set_mcp_credential(
        credential_source,
        golem_service_base::clients::registry::McpRuntimeCredential {
            credential: None,
            oauth_grant_generation: None,
        },
    );

    let agent_id = agent_key!("ToolStreamingCaller", "dynamic-mcp-monomorphic");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let result = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "dynamic_mcp_stdout_probe",
            data_value!("acceptance"),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "stdout:monomorphic(acceptance)");
    let observed = requests.lock().unwrap().clone();
    assert_eq!(observed.len(), 1);
    assert_eq!(
        observed[0]["params"]["arguments"]["value"],
        "monomorphic(acceptance)"
    );

    drop(server);
    environment_state.clear_mcp_observations();
    environment_state.clear_mcp_credentials();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        None,
    );
    executor.simulated_crash(&worker_id).await?;
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let _: String = executor
        .invoke_and_await_agent(&caller_component, &agent_id, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(environment_state.mcp_observation_requests().len(), 1);
    assert_eq!(environment_state.mcp_credential_requests().len(), 1);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn overlapping_middleware_exposes_public_ancestry_across_replay(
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-overlap")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let overlapping = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-overlapping")
        .unwrap();
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    )
    .bound_to(agent_type.0.as_str())
    .build();
    install_middleware_chain_from_source(
        &mut deployment,
        &agent_type,
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(
            overlapping.name.as_str(),
            empty_middleware_parameters(overlapping),
        )],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-overlap");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let results: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_modes",
            data_value!("overlap"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        results,
        [
            "overlapping[leaf(overlap-left(sync-overlap))|leaf(overlap-right(sync-overlap))]",
            "fire-and-forget-admitted",
            "overlapping[leaf(overlap-left(async-overlap))|leaf(overlap-right(async-overlap))]",
        ]
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let starts = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(parameters)
                if parameters.function_name == "golem::entity::invoke" =>
            {
                Some((
                    entry.oplog_index,
                    parameters.parent_start_index,
                    &entry.attribution,
                ))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let roots = starts
        .iter()
        .filter(|(_, _, attribution)| {
            matches!(
                attribution,
                PublicOplogEntryAttribution::Entity(context)
                    if context.invocation.entity.kind == PublicAgentEntityKind::ToolMiddleware
                        && context.invocation.entity.name == "streaming-overlapping"
                        && context.ancestors.is_empty()
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(roots.len(), 3, "one root plan per outer call mode");
    for (root, parent, _) in roots {
        assert!(
            parent.is_some(),
            "root entity invocations are parented to AgentInvocationStarted"
        );
        let children = starts
            .iter()
            .filter(|(_, parent, _)| *parent == Some(*root))
            .collect::<Vec<_>>();
        assert_eq!(children.len(), 2, "overlap must invoke the leaf twice");
        assert!(children.iter().all(|(_, _, attribution)| {
            matches!(
                attribution,
                PublicOplogEntryAttribution::Entity(context)
                    if context.invocation.entity.kind == PublicAgentEntityKind::Tool
                        && context.invocation.entity.name == "middleware-probe"
                        && context.ancestors.len() == 1
                        && context.ancestors[0].entity.kind
                            == PublicAgentEntityKind::ToolMiddleware
                        && context.ancestors[0].entity.name == "streaming-overlapping"
                        && context.ancestors[0].start_index == *root
            )
        }));
    }

    let short_circuit = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-short-circuit")
        .unwrap();
    let mut redeployed = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools,
    )
    .bound_to(agent_type.0.as_str())
    .build();
    install_middleware_chain_from_source(
        &mut redeployed,
        &agent_type,
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(
            short_circuit.name.as_str(),
            empty_middleware_parameters(short_circuit),
        )],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(redeployed),
    );
    executor.simulated_crash(&worker_id).await?;
    let after_redeployment: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "middleware_probe_modes",
            data_value!("redeployed"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        after_redeployment,
        [
            "short(sync-redeployed)",
            "fire-and-forget-admitted",
            "short(async-redeployed)",
        ]
    );
    let replayed_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let replayed_overlap_roots = replayed_oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.attribution,
                PublicOplogEntryAttribution::Entity(context)
                    if context.invocation.entity.kind == PublicAgentEntityKind::ToolMiddleware
                        && context.invocation.entity.name == "streaming-overlapping"
                        && context.ancestors.is_empty()
            ) && matches!(
                &entry.entry,
                PublicOplogEntry::Start(parameters)
                    if parameters.function_name == "golem::entity::invoke"
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(replayed_overlap_roots.len(), 3);
    for root in replayed_overlap_roots {
        let descendants = replayed_oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.attribution,
                    PublicOplogEntryAttribution::Entity(context)
                        if context.invocation.entity.kind == PublicAgentEntityKind::Tool
                            && context.invocation.entity.name == "middleware-probe"
                            && context.ancestors.len() == 1
                            && context.ancestors[0].start_index == root.oplog_index
                ) && matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(parameters)
                        if parameters.function_name == "golem::entity::invoke"
                )
            })
            .count();
        assert_eq!(descendants, 2);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn successful_middleware_parent_waits_for_admitted_dropped_child_observer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_agent_sockets(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-early-return")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let early = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-early-return")
        .unwrap();
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("middleware-probe").unwrap();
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
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![(early.name.as_str(), empty_middleware_parameters(early))],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent_id = agent_key!("ToolStreamingCaller", "middleware-early-return");
    executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;

    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "middleware_probe_once",
        data_value!("parent"),
    );
    tokio::pin!(invocation);
    let child = tokio::select! {
        result = invocation.as_mut() => {
            panic!("successful parent completed before child admission: {result:?}")
        }
        child = checkpoints.reach("middleware-early-child") => {
            child?
        }
    };
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), invocation.as_mut())
            .await
            .is_err(),
        "successful parent completed while its admitted child effect was still blocked"
    );
    child.release().expect("release admitted middleware child");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "early-return(parent)");

    drop(checkpoints);
    Ok(())
}

/// A provider promise checkpoint whose HTTP announcement stays pending until the test releases
/// it.
struct HeldPromiseCheckpoint {
    promise: PromiseCheckpoint,
    release: tokio::sync::oneshot::Sender<()>,
}

impl HeldPromiseCheckpoint {
    fn release(self) -> anyhow::Result<()> {
        self.release
            .send(())
            .map_err(|_| anyhow::anyhow!("the held `{}` request was dropped", self.promise.name))
    }
}

async fn next_held_promise_checkpoint(
    arrivals: &mut tokio::sync::mpsc::UnboundedReceiver<HeldPromiseCheckpoint>,
    expected: &str,
) -> anyhow::Result<HeldPromiseCheckpoint> {
    let arrival = tokio::time::timeout(SETTLE_TIMEOUT, arrivals.recv())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for `{expected}` checkpoint"))?
        .ok_or_else(|| anyhow::anyhow!("checkpoint server stopped before `{expected}`"))?;
    assert_eq!(arrival.promise.name, expected);
    Ok(arrival)
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn typed_tool_output_stream_waits_for_producer_and_is_durable_through_nonidentity_middleware(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(|config| {
            config.limits.live_stream_event_broadcast_capacity =
                std::num::NonZeroUsize::new(1).unwrap();
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let provider_checkpoint_port = listener.local_addr()?.port();
    let (arrivals, mut provider_checkpoints) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/{name}",
        post(move |Path(name): Path<String>, body: Bytes| {
            let arrivals = arrivals.clone();
            async move {
                let (release, wait) = tokio::sync::oneshot::channel();
                let oplog_index = OplogIndex::from_u64(
                    std::str::from_utf8(&body)
                        .expect("promise checkpoint body is UTF-8")
                        .parse()
                        .expect("promise checkpoint body is an oplog index"),
                );
                arrivals
                    .send(HeldPromiseCheckpoint {
                        promise: PromiseCheckpoint { name, oplog_index },
                        release,
                    })
                    .expect("record held HTTP checkpoint");
                // Keep the HTTP request pending, not a promise wait that can unload the owner.
                if wait.await.is_ok() {
                    axum::http::StatusCode::NO_CONTENT
                } else {
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }
            }
        }),
    );
    let provider_checkpoint_server =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve held HTTP checkpoints");
        }));
    let mut caller_checkpoints = PromiseCheckpointServer::start().await?;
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-typed-output")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("typed-output-stream").unwrap();
    let plain_deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools.clone(),
    )
    .bound_to(agent_type.0.as_str())
    .build();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(plain_deployment.clone()),
    );
    let mut env = caller_checkpoints.agent_env("CALLER");
    env.insert(
        "PROVIDER_PROMISE_CHECKPOINT_PORT".to_string(),
        provider_checkpoint_port.to_string(),
    );
    let direct_id = agent_key!("ToolStreamingCaller", "typed-output-direct");
    let direct_worker = executor
        .start_agent_with(
            &caller_component.id,
            direct_id.clone(),
            env.clone(),
            Vec::new(),
        )
        .await?;
    let _output = executor.capture_output(&direct_worker).await?;
    let direct_executor = executor.clone();
    let direct_component = caller_component.clone();
    let direct_invocation_id = direct_id.clone();
    let direct_call = tokio::spawn(async move {
        direct_executor
            .invoke_and_await_agent(
                &direct_component,
                &direct_invocation_id,
                "consume_typed_output",
                data_value!(false, "direct"),
            )
            .await
    });
    let provider =
        next_held_promise_checkpoint(&mut provider_checkpoints, "typed-output-after-first").await?;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            caller_checkpoints.recv()
        )
        .await
        .is_err(),
        "the caller must not receive the typed stream before its producer completes"
    );
    assert!(
        !direct_call.is_finished(),
        "the invocation result must remain hidden while the producer is gated"
    );
    {
        let oplog = executor
            .get_oplog(&direct_worker, OplogIndex::INITIAL)
            .await?;
        let entity_starts = oplog
            .iter()
            .filter_map(|entry| matches!(&entry.entry, PublicOplogEntry::Start(parameters) if parameters.function_name == "golem::entity::invoke").then_some(entry.oplog_index))
            .collect::<Vec<_>>();
        assert!(
            !entity_starts.is_empty()
                && oplog.iter().all(|entry| !matches!(&entry.entry, PublicOplogEntry::End(parameters) if entity_starts.contains(&parameters.start_index))),
            "the tool entity must remain unterminated while its producer gate is blocked"
        );
    }
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&direct_worker, provider.promise.oplog_index)
                .await?,
            Vec::new(),
        )
        .await?;
    provider
        .release()
        .expect("release direct typed output producer");
    let caller = caller_checkpoints
        .reach("caller-consumed-first-typed-output")
        .await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&direct_worker, caller.oplog_index)
                .await?,
            Vec::new(),
        )
        .await?;
    let direct = direct_call.await??;
    let direct: Vec<TypedOutputEvidence> = direct.into_typed()?;
    let expected = vec![
        TypedOutputEvidence {
            label: "direct-first".to_string(),
            ordinal: 11,
        },
        TypedOutputEvidence {
            label: "direct-second".to_string(),
            ordinal: 29,
        },
        TypedOutputEvidence {
            label: "direct-third".to_string(),
            ordinal: 47,
        },
    ];
    assert_eq!(direct, expected);

    let universal = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-pass-through")
        .unwrap();
    let projection = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-typed-output-projection")
        .unwrap();
    let mut decorated_deployment = plain_deployment;
    install_middleware_chain_from_source(
        &mut decorated_deployment,
        &agent_type,
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![
            (
                universal.name.as_str(),
                empty_middleware_parameters(universal),
            ),
            (
                projection.name.as_str(),
                empty_middleware_parameters(projection),
            ),
        ],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(decorated_deployment),
    );
    let decorated_id = agent_key!("ToolStreamingCaller", "typed-output-decorated");
    let decorated_worker = executor
        .start_agent_with(&caller_component.id, decorated_id.clone(), env, Vec::new())
        .await?;
    let key = IdempotencyKey::fresh();
    let invocation_executor = executor.clone();
    let invocation_component = caller_component.clone();
    let invocation_id = decorated_id.clone();
    let invocation_key = key.clone();
    let invocation = tokio::spawn(async move {
        invocation_executor
            .invoke_and_await_agent_with_key(
                &invocation_component,
                &invocation_id,
                &invocation_key,
                "consume_typed_output",
                data_value!(true, "decorated"),
            )
            .await
    });
    let _provider_gate =
        next_held_promise_checkpoint(&mut provider_checkpoints, "typed-output-after-first").await?;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            caller_checkpoints.recv()
        )
        .await
        .is_err(),
        "projected output must remain hidden until the inner producer completes"
    );
    assert!(!invocation.is_finished());
    let blocked_oplog = executor
        .get_oplog(&decorated_worker, OplogIndex::INITIAL)
        .await?;
    let blocked_entity_starts = blocked_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(parameters)
                if parameters.function_name == "golem::entity::invoke" =>
            {
                Some((entry.oplog_index, parameters.parent_start_index))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(blocked_entity_starts.len(), 3);
    let owned_agent_id = decorated_worker.clone();
    let active = executor
        .active_entity_metadata(&owned_agent_id)
        .await
        .expect("streaming caller is active");
    for (start, parent) in &blocked_entity_starts {
        if parent.is_some_and(|parent| {
            blocked_entity_starts
                .iter()
                .any(|(start, _)| *start == parent)
        }) {
            assert!(
                blocked_oplog.iter().all(|entry| {
                    !matches!(&entry.entry, PublicOplogEntry::End(parameters) if parameters.start_index == *start)
                        && !matches!(&entry.entry, PublicOplogEntry::Cancelled(parameters) if parameters.start_index == *start)
                }),
                "entities still producing output must have no terminal after only their first item"
            );
        }
        assert!(
            active
                .tool_operations
                .operations
                .iter()
                .any(|operation| operation.start_index == Some(*start)),
            "every accepted operation must remain registered until its children settle"
        );
    }
    invocation.abort();
    let _ = invocation.await;
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let resumed_executor = executor.clone();
    let resumed_component = caller_component.clone();
    let resumed_id = decorated_id.clone();
    let resumed_key = key.clone();
    let resumed_call = tokio::spawn(async move {
        resumed_executor
            .invoke_and_await_agent_with_key(
                &resumed_component,
                &resumed_id,
                &resumed_key,
                "consume_typed_output",
                data_value!(true, "decorated"),
            )
            .await
    });
    let replayed_provider_gate =
        next_held_promise_checkpoint(&mut provider_checkpoints, "typed-output-after-first").await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(
                    &decorated_worker,
                    replayed_provider_gate.promise.oplog_index,
                )
                .await?,
            Vec::new(),
        )
        .await?;
    replayed_provider_gate
        .release()
        .expect("release replayed typed output producer");
    let caller_promise = caller_checkpoints
        .reach("caller-consumed-first-typed-output")
        .await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &executor
                .promise_id(&decorated_worker, caller_promise.oplog_index)
                .await?,
            Vec::new(),
        )
        .await?;
    let resumed = resumed_call.await??;
    let decorated: Vec<TypedOutputEvidence> = resumed.into_typed()?;
    assert_eq!(
        decorated,
        expected
            .into_iter()
            .map(|item| TypedOutputEvidence {
                label: item.label.replace("direct", "decorated"),
                ordinal: item.ordinal,
            })
            .collect::<Vec<_>>()
    );
    let oplog = executor
        .get_oplog(&decorated_worker, OplogIndex::INITIAL)
        .await?;
    let entity_start_indices = oplog
        .iter()
        .filter_map(|entry| matches!(&entry.entry, PublicOplogEntry::Start(parameters) if parameters.function_name == "golem::entity::invoke").then_some(entry.oplog_index))
        .collect::<Vec<_>>();
    let entity_ends = oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(parameters) if entity_start_indices.contains(&parameters.start_index)))
        .count();
    assert_eq!(
        entity_start_indices.len(),
        3,
        "universal middleware, typed middleware, and provider execute once each"
    );
    assert_eq!(
        entity_ends, 3,
        "universal middleware, typed middleware, and provider terminate once each"
    );
    assert!(provider_checkpoints.try_recv().is_err());
    assert!(caller_checkpoints.try_next().is_none());
    provider_checkpoint_server.abort();
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn component_tool_result_journal_survives_a_crash_before_its_entity_terminal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::StreamSessionRecord;
    use golem_common::model::oplog::payload::types::{
        RecordedToolResult, SerializableToolOperationTerminal,
    };
    use golem_common::model::oplog::{HostResponse, OplogEntry};
    use golem_worker_executor_test_utils::RpcCheckpoint;

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let mut provider_arrivals = PromiseCheckpointServer::start().await?;
    let mut caller_arrivals = PromiseCheckpointServer::start().await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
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
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let agent = agent_key!("ToolStreamingCaller", "journal-before-tool-end");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            provider_arrivals
                .agent_env("PROVIDER")
                .into_iter()
                .chain(caller_arrivals.agent_env("CALLER"))
                .collect(),
            vec![],
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_rpc_commit(&worker.agent_id, RpcCheckpoint::ResultJournal)
        .await;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = caller_component.clone();
        let agent = agent.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &key,
                    "consume_typed_output",
                    data_value!(false, "journal"),
                )
                .await
        }
    });
    gate.committed().await;
    let prefix = executor.stored_oplog(&worker.agent_id).await;
    let mut journals = Vec::new();
    for (offset, entry) in prefix.iter().enumerate() {
        if let OplogEntry::StreamSession {
            record,
            entity_parent_start_index,
            ..
        } = entry
            && let StreamSessionRecord::RemoteResult(result) = executor
                .stored_payload(&worker.agent_id, record.clone())
                .await?
        {
            journals.push((
                OplogIndex::from_u64(offset as u64 + 1),
                *entity_parent_start_index,
                result,
            ));
        }
    }
    assert_eq!(journals.len(), 1);
    let (index, Some(entity), _) = &journals[0] else {
        panic!("tool journal must have entity attribution")
    };
    assert!(!prefix.iter().any(
        |entry| matches!(entry, OplogEntry::End { start_index, .. } if start_index == entity)
    ));
    gate.abort_return();
    invocation.abort();
    let _ = invocation.await;
    drop(gate);
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let resumed = tokio::spawn({
        let executor = executor.clone();
        let component = caller_component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &key,
                    "consume_typed_output",
                    data_value!(false, "journal"),
                )
                .await
        }
    });
    let provider_checkpoint = provider_arrivals.reach("typed-output-after-first").await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &provider_checkpoint).await?;
    executor
        .complete_promise(
            &context.default_environment_id,
            &PromiseId {
                agent_id: worker.agent_id,
                fingerprint: executor.get_worker_metadata(&worker).await?.fingerprint,
                oplog_idx: provider_checkpoint.oplog_index,
            },
            vec![],
        )
        .await?;
    let caller_checkpoint = caller_arrivals
        .reach("caller-consumed-first-typed-output")
        .await?;
    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &caller_checkpoint).await?;
    executor
        .complete_promise(
            &context.default_environment_id,
            &PromiseId {
                agent_id: worker.agent_id,
                fingerprint: executor.get_worker_metadata(&worker).await?.fingerprint,
                oplog_idx: caller_checkpoint.oplog_index,
            },
            vec![],
        )
        .await?;
    let result = resumed.await??.into_typed::<Vec<TypedOutputEvidence>>()?;
    assert_eq!(
        result,
        vec![
            TypedOutputEvidence {
                label: "journal-first".into(),
                ordinal: 11
            },
            TypedOutputEvidence {
                label: "journal-second".into(),
                ordinal: 29
            },
            TypedOutputEvidence {
                label: "journal-third".into(),
                ordinal: 47
            },
        ]
    );
    let history = executor.stored_oplog(&worker.agent_id).await;
    let mut recovered = Vec::new();
    let mut terminals = Vec::new();
    for (offset, entry) in history.iter().enumerate() {
        match entry {
            OplogEntry::StreamSession {
                record,
                entity_parent_start_index,
                ..
            } => {
                if let StreamSessionRecord::RemoteResult(result) = executor
                    .stored_payload(&worker.agent_id, record.clone())
                    .await?
                {
                    recovered.push((
                        OplogIndex::from_u64(offset as u64 + 1),
                        *entity_parent_start_index,
                        result,
                    ));
                }
            }
            OplogEntry::End {
                start_index,
                response: Some(response),
                ..
            } if start_index == entity => {
                let HostResponse::EntityInvocation(response) = executor
                    .stored_payload(&worker.agent_id, response.clone())
                    .await?
                else {
                    panic!("expected entity terminal")
                };
                terminals.push(
                    SerializableToolOperationTerminal::from_value(response.result.unwrap().value())
                        .unwrap(),
                );
            }
            _ => {}
        }
    }
    assert_eq!(recovered, journals);
    let [terminal] = terminals.as_slice() else {
        panic!("expected one entity terminal")
    };
    let RecordedToolResult::Remote { reference, .. } = &terminal.result else {
        panic!("terminal duplicates the result")
    };
    assert_eq!(reference.index, *index);
    assert_eq!(reference.session_key, journals[0].2.session_key);
    let public = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(public.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == *entity)
    ));
    assert!(
        provider_arrivals.try_next().is_none(),
        "replay must not repeat the producer effect"
    );
    drop(provider_arrivals);
    drop(caller_arrivals);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn typed_tool_output_tcp_atomic_checkpoint_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_agent_sockets(deps, &context, overrides()).await?;
    let mut provider_checkpoints = CrashCheckpointServer::start().await?;
    let mut caller_checkpoints = CrashCheckpointServer::start().await?;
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-typed-output-tcp-restart")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let universal = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-pass-through")
        .unwrap();
    let projection = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-typed-output-projection")
        .unwrap();
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("typed-output-stream").unwrap();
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
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![
            (
                universal.name.as_str(),
                empty_middleware_parameters(universal),
            ),
            (
                projection.name.as_str(),
                empty_middleware_parameters(projection),
            ),
        ],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent_id = agent_key!("ToolStreamingCaller", "typed-output-tcp-restart");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            provider_checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain(caller_checkpoints.agent_env("CALLER"))
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let invocation_executor = executor.clone();
    let invocation_component = caller_component.clone();
    let invocation_id = agent_id.clone();
    let invocation_key = key.clone();
    let invocation = tokio::spawn(async move {
        invocation_executor
            .invoke_and_await_agent_with_key(
                &invocation_component,
                &invocation_id,
                &invocation_key,
                "consume_typed_output",
                data_value!(true, "tcp-restart"),
            )
            .await
    });
    let provider_gate = provider_checkpoints
        .reach("typed-output-after-first")
        .await?;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            caller_checkpoints.recv()
        )
        .await
        .is_err(),
        "the typed stream must not reach the caller before producer completion"
    );
    assert!(!invocation.is_finished());
    let before_crash = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let entity_starts = before_crash
        .iter()
        .filter_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(parameters) if parameters.function_name == "golem::entity::invoke")
                .then_some(entry.oplog_index)
        })
        .collect::<Vec<_>>();
    assert_eq!(entity_starts.len(), 3);
    assert!(
        before_crash.iter().all(|entry| {
            !matches!(&entry.entry, PublicOplogEntry::End(parameters) if entity_starts.contains(&parameters.start_index))
        }),
        "no entity result may become visible before the producer finishes"
    );

    invocation.abort();
    let _ = invocation.await;
    drop(provider_gate);
    drop(executor);

    let executor = start_with_agent_sockets(deps, &context, overrides()).await?;
    let resumed_executor = executor.clone();
    let resumed_component = caller_component.clone();
    let resumed_id = agent_id.clone();
    let resumed_key = key.clone();
    let resumed = tokio::spawn(async move {
        resumed_executor
            .invoke_and_await_agent_with_key(
                &resumed_component,
                &resumed_id,
                &resumed_key,
                "consume_typed_output",
                data_value!(true, "tcp-restart"),
            )
            .await
    });
    let replayed_provider_gate = provider_checkpoints
        .reach("typed-output-after-first")
        .await?;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            caller_checkpoints.recv()
        )
        .await
        .is_err(),
        "the replayed typed stream must not reach the caller before producer completion"
    );
    replayed_provider_gate
        .release()
        .expect("release replayed provider TCP atomic gate");
    let replayed_caller_gate = caller_checkpoints
        .reach("caller-consumed-first-typed-output")
        .await?;
    replayed_caller_gate
        .release()
        .expect("release replayed caller TCP atomic gate");
    let result: Vec<TypedOutputEvidence> = resumed.await??.into_typed()?;
    assert_eq!(
        result,
        vec![
            TypedOutputEvidence {
                label: "tcp-restart-first".to_string(),
                ordinal: 11,
            },
            TypedOutputEvidence {
                label: "tcp-restart-second".to_string(),
                ordinal: 29,
            },
            TypedOutputEvidence {
                label: "tcp-restart-third".to_string(),
                ordinal: 47,
            },
        ]
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let entity_ends = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(parameters) if entity_starts.contains(&parameters.start_index))
        })
        .count();
    assert_eq!(
        entity_ends, 3,
        "every middleware and provider layer settles once"
    );
    assert!(provider_checkpoints.try_next().is_none());
    assert!(caller_checkpoints.try_next().is_none());
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn typed_tool_input_stream_is_durable_through_universal_and_nonidentity_middleware(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let mut provider_checkpoints = PromiseCheckpointServer::start().await?;
    let mut caller_checkpoints = PromiseCheckpointServer::start().await?;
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
            "golem_it_tool_streaming_rust_middleware_release",
        )
        .name("golem-it:tool-streaming-rust-middleware-typed-input")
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
            .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
        false,
        true,
    )
    .await?;
    let agent_type = AgentTypeName("ToolStreamingCaller".to_string());
    let tool_name = ToolName::try_from("typed-input-stream").unwrap();
    let plain_deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools,
    )
    .bound_to(agent_type.0.as_str())
    .build();
    let universal = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-universal-pass-through")
        .unwrap();
    let projection = middleware_metadata
        .tool_middlewares
        .iter()
        .find(|definition| definition.name == "streaming-typed-input-projection")
        .unwrap();
    let mut decorated_deployment = plain_deployment.clone();
    install_middleware_chain_from_source(
        &mut decorated_deployment,
        &agent_type,
        &tool_name,
        middleware_component.id,
        middleware_component.revision,
        "golem-it:tool-streaming-rust-middleware",
        &middleware_metadata.tool_middlewares,
        vec![
            (
                universal.name.as_str(),
                empty_middleware_parameters(universal),
            ),
            (
                projection.name.as_str(),
                empty_middleware_parameters(projection),
            ),
        ],
    );
    let env = provider_checkpoints
        .agent_env("PROVIDER")
        .into_iter()
        .chain(caller_checkpoints.agent_env("CALLER"))
        .collect::<HashMap<_, _>>();
    let mut invocations = Vec::new();
    let mut promises = Vec::new();
    let mut workers = Vec::new();
    for (decorated, name, deployment) in [
        (false, "typed-input-direct", plain_deployment),
        (true, "typed-input-decorated", decorated_deployment),
    ] {
        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(deployment),
        );
        let agent_id = agent_key!("ToolStreamingCaller", name);
        let worker_id = executor
            .start_agent_with(
                &caller_component.id,
                agent_id.clone(),
                env.clone(),
                Vec::new(),
            )
            .await?;
        let key = IdempotencyKey::fresh();
        let invocation_executor = executor.clone();
        let invocation_component = caller_component.clone();
        let invocation_id = agent_id.clone();
        let invocation_key = key.clone();
        let invocation = tokio::spawn(async move {
            invocation_executor
                .invoke_and_await_agent_with_key(
                    &invocation_component,
                    &invocation_id,
                    &invocation_key,
                    "produce_typed_input",
                    data_value!(decorated),
                )
                .await
        });
        let caller_promise = caller_checkpoints
            .reach("typed-input-caller-produced-first")
            .await?;
        wait_for_promise_checkpoint_to_await(&executor, &worker_id.agent_id, &caller_promise)
            .await?;
        let provider_promise = provider_checkpoints
            .reach("typed-input-provider-consumed-first")
            .await?;
        wait_for_promise_checkpoint_to_await(&executor, &worker_id.agent_id, &provider_promise)
            .await?;
        assert!(
            !invocation.is_finished(),
            "input drain completed before the caller producer was released"
        );
        invocations.push(invocation);
        promises.push((worker_id.clone(), caller_promise, provider_promise));
        workers.push((decorated, agent_id, worker_id, key));
    }
    for invocation in invocations {
        invocation.abort();
        let _ = invocation.await;
    }
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides()).await?;
    for (worker_id, caller_promise, provider_promise) in promises {
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &executor
                    .promise_id(&worker_id, caller_promise.oplog_index)
                    .await?,
                Vec::new(),
            )
            .await?;
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &executor
                    .promise_id(&worker_id, provider_promise.oplog_index)
                    .await?,
                Vec::new(),
            )
            .await?;
    }
    for (decorated, agent_id, worker_id, key) in workers {
        let evidence: Vec<TypedInputEvidence> = executor
            .invoke_and_await_agent_with_key(
                &caller_component,
                &agent_id,
                &key,
                "produce_typed_input",
                data_value!(decorated),
            )
            .await?
            .into_typed()?;
        let expected = if decorated {
            vec![
                ("jade-first", 83),
                ("jade-second", 131),
                ("jade-third", 197),
            ]
        } else {
            vec![
                ("amber-first", 17),
                ("amber-second", 43),
                ("amber-third", 71),
            ]
        };
        assert_eq!(
            evidence,
            expected
                .into_iter()
                .map(|(label, ordinal)| TypedInputEvidence {
                    label: label.to_string(),
                    ordinal,
                })
                .collect::<Vec<_>>()
        );
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let starts = oplog
            .iter()
            .filter_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(parameters) if parameters.function_name == "golem::entity::invoke")
                    .then_some(entry.oplog_index)
            })
            .collect::<Vec<_>>();
        let ends = oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(parameters) if starts.contains(&parameters.start_index))
            })
            .count();
        assert_eq!(starts.len(), if decorated { 3 } else { 1 });
        assert_eq!(ends, starts.len());
    }
    if let Some(unexpected) = provider_checkpoints.try_next() {
        panic!("unexpected provider checkpoint after reconstruction: {unexpected:?}");
    }
    assert!(caller_checkpoints.try_next().is_none());
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[timeout("2m")]
async fn cancelled_typed_tool_with_an_input_stream_fails_its_session_live_and_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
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
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );
    let mut provider_checkpoints = PromiseCheckpointServer::start().await?;
    let mut caller_checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!("ToolStreamingCaller", "session-failure-cancellation");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            provider_checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain(caller_checkpoints.agent_env("CALLER"))
                .collect(),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "cancel_typed_input",
        data_value!(),
    );
    let cancel = async {
        let caller = caller_checkpoints
            .reach("typed-input-before-cancel")
            .await?;
        let provider = provider_checkpoints
            .reach("typed-input-provider-consumed-first")
            .await?;
        wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &provider).await?;
        executor
            .complete_promise(
                &context.default_environment_id,
                &executor.promise_id(&worker, caller.oplog_index).await?,
                Vec::new(),
            )
            .await?;
        Ok::<(), anyhow::Error>(())
    };
    let (result, ()) = tokio::try_join!(async { invocation.await?.into_typed::<bool>() }, cancel)?;
    assert!(
        result,
        "the tool did not return its typed cancellation result"
    );
    let finished_sessions = |oplog: &[PublicOplogEntryWithIndex]| {
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamSession(session) => {
                    match StreamSessionRecord::from_value(session.record.value()).unwrap() {
                        StreamSessionRecord::Finished(record) => Some(record.result),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let live = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        finished_sessions(&live),
        vec![Err(SessionFailure::Interrupted(
            golem_common::model::InterruptKind::EntityCancellation
        ))]
    );
    assert!(live.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel)
        if live.iter().any(|entry| entry.oplog_index == cancel.start_index
            && matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::entity::invoke")))));

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let probe: String = executor
        .invoke_and_await_agent(&caller_component, &agent, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(probe, "replayed");
    let replayed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        replayed[..live.len()]
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        live.iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        "recovery changed the recorded history of the cancelled invocation"
    );
    assert_eq!(
        finished_sessions(&replayed),
        finished_sessions(&live),
        "replay finished the tool session again"
    );
    assert!(
        caller_checkpoints.try_next().is_none() && provider_checkpoints.try_next().is_none(),
        "completed replay repeated a checkpoint request"
    );
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn concurrent_tool_attempt_identity_survives_reordered_admission_and_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(ReorderedToolActivationService::default());
    let executor = start_with_agent_sockets(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..Default::default()
        },
    )
    .await?;
    let mut provider_checkpoints = CrashCheckpointServer::start().await?;
    let mut caller_checkpoints = CrashCheckpointServer::start().await?;

    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_path = deps
        .component_directory
        .join(format!("{}.wasm", provider.wasm_name));
    let metadata = extract_component_metadata(&provider_path, false, true).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to("ToolStreamingCaller")
                .build(),
        ),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "attempt-identity-replay");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            provider_checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain(caller_checkpoints.agent_env("CALLER"))
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let owned_agent_id = worker_id.clone();

    let call = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "concurrent_attempt_identity_replay",
        data_value!(),
    );
    let crash_and_replay = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            environment_state.wait_for_first_call_to_block(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("first activation lookup did not block"))?;
        let original_provider = provider_checkpoints
            .reach("attempt-identity-accepted")
            .await?;
        original_provider
            .release()
            .map_err(|_| anyhow::anyhow!("original accepted tool checkpoint was dropped"))?;
        wait_for_active_tool_operations(&executor, &owned_agent_id, 0).await?;
        environment_state.release_first_call();

        let original = caller_checkpoints
            .reach("concurrent-attempt-identities")
            .await?;
        assert_eq!(environment_state.activation_calls(), 2);

        executor.simulated_crash(&worker_id).await?;
        drop(original);

        assert_eq!(
            environment_state.activation_calls(),
            2,
            "replay must claim both attempts without repeating admission"
        );
        let replayed = caller_checkpoints
            .reach("concurrent-attempt-identities")
            .await?;
        replayed
            .release()
            .map_err(|_| anyhow::anyhow!("replayed attempt-identity checkpoint was dropped"))?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, ()) = tokio::try_join!(call, crash_and_replay)?;
    let outcomes: Vec<String> = result.into_typed()?;
    assert_eq!(outcomes, ["rejected", "accepted"]);
    assert_eq!(environment_state.activation_calls(), 2);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let accepted_start = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("second attempt retained its accepted Start");
    let rejected_start = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::tool::internal::invocation-rejected" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("first attempt retained its rejected Start");
    assert!(
        accepted_start < rejected_start,
        "the later accepted attempt must be durably ordered before the earlier rejected attempt"
    );
    assert!(
        executor
            .active_entity_metadata(&owned_agent_id)
            .await
            .is_none_or(|active| active.tool_operations.operations.is_empty())
    );

    executor.delete_worker(&worker_id).await?;
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_entity_vetoes_owner_suspension_until_cancelled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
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
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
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
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut state =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    let native = native_deployment_state(
        context.account_id,
        "ToolStreamingCaller",
        streaming,
        native_test_tool_metadata(),
    );
    state.registered_tools.extend(native.registered_tools);
    for (owner, bindings) in native.tool_bindings {
        state
            .tool_bindings
            .entry(owner)
            .or_default()
            .extend(bindings);
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(state),
    );
    let agent = agent_key!("ToolStreamingCaller", "native-veto-long-clock");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let gate = executor
        .invoke_and_await_agent(&caller_component, &agent, "native_veto_gate", data_value!())
        .await?
        .into_return_value()
        .expect("promise gate");
    let gate_promise_id = PromiseId::from_value(&gate).expect("promise gate id");
    let loads = executor.instance_load_count(&worker.agent_id);
    let effects = executor.native_test_effect_count();
    let owned = worker.clone();
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "native_veto_with_long_clock",
        crate::raw_params(vec![gate]),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("native gate finished early: {result:?}"),
        started = tokio::time::timeout(Duration::from_secs(10), async {
            while executor.native_test_effect_count() == effects {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }) => { started?; }
    }
    tokio::select! {
        result = &mut invocation => panic!("native gate finished early: {result:?}"),
        _ = async {
            let until = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(executor.worker_is_loaded(&owned).await, "executing native must veto unloading");
                assert_eq!(executor.instance_load_count(&worker.agent_id), loads);
                assert!(!executor.get_oplog(&worker, OplogIndex::INITIAL).await.unwrap()
                    .iter().any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_))),
                    "executing native must veto automatic suspension");
            }
        } => {}
    }
    assert_eq!(executor.native_test_effect_count(), effects + 1);
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &gate_promise_id,
            vec![],
        )
        .await?;
    tokio::select! {
        result = &mut invocation => panic!("timer finished before unloading: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(10), async {
            executor.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(8)).await?;
            while executor.worker_is_loaded(&owned).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let result = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, ["cancelled", "20", "settled"]);
    assert!(executor.instance_load_count(&worker.agent_id) > loads);
    assert_eq!(
        executor.native_test_effect_count(),
        effects + 1,
        "cancelled native must not repeat live effects during replay"
    );
    let follow_up = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "clock_races_through_tool_entity",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(follow_up, ["2", "2", "timer", "flag", "settled"]);
    assert_eq!(executor.native_test_effect_count(), effects + 1);
    executor.delete_worker(&worker).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_tool_config_uses_owner_binding_without_host_privilege(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent::AgentConfigEntryDto;
    use golem_common::model::agent_config::CanonicalAgentConfigPath;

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
    let configured = |allowed: &str, denied: &str| {
        vec![
            AgentConfigEntryDto {
                path: vec!["allowed".to_string()],
                value: serde_json::json!(allowed).into(),
            },
            AgentConfigEntryDto {
                path: vec!["denied".to_string()],
                value: serde_json::json!(denied).into(),
            },
        ]
    };
    let narrowed_component = executor
        .component_dep(&context.default_environment_id, caller)
        .unique()
        .name("native-config-narrowed")
        .with_agent_config(
            "ToolStreamingCaller",
            configured("narrowed-allowed", "narrowed-denied"),
        )
        .store()
        .await?;
    let empty_component = executor
        .component_dep(&context.default_environment_id, caller)
        .unique()
        .name("native-config-empty")
        .with_agent_config(
            "ToolStreamingCaller",
            configured("empty-allowed", "empty-denied"),
        )
        .store()
        .await?;
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName("ToolStreamingCaller".to_string()),
    };
    let tool_name = ToolName::try_from("native-streaming").unwrap();
    for (component, scope) in [
        (
            &narrowed_component,
            ConfigKeyScope::Keys(BTreeSet::from([CanonicalAgentConfigPath(vec![
                "allowed".to_string(),
            ])])),
        ),
        (&empty_component, ConfigKeyScope::Keys(BTreeSet::new())),
    ] {
        let mut deployment = native_deployment_state(
            context.account_id,
            "ToolStreamingCaller",
            streaming.clone(),
            native_test_tool_metadata(),
        );
        deployment
            .tool_bindings
            .get_mut(&owner)
            .unwrap()
            .get_mut(&tool_name)
            .unwrap()
            .config_keys_readable = scope;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            component.id,
            component.revision,
            Some(deployment),
        );
    }

    let narrowed = agent_key!("ToolStreamingCaller", "native-config-narrowed");
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &narrowed_component,
                &narrowed,
                "native_config",
                data_value!("allowed")
            )
            .await?
            .into_typed::<String>()?,
        "narrowed-allowed"
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &narrowed_component,
                &narrowed,
                "native_config",
                data_value!("denied")
            )
            .await?
            .into_typed::<String>()?,
        "denied"
    );
    let empty = agent_key!("ToolStreamingCaller", "native-config-empty");
    for key in ["allowed", "denied"] {
        assert_eq!(
            executor
                .invoke_and_await_agent(&empty_component, &empty, "native_config", data_value!(key))
                .await?
                .into_typed::<String>()?,
            "denied"
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_tool_runs_all_modes_streams_cancellation_overlap_and_replay(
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
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(native_deployment_state(
            context.account_id,
            "ToolStreamingCaller",
            streaming.clone(),
            native_test_tool_metadata(),
        )),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "native-runtime");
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

    let isolated_context = TestContext::new(last_unique_id);
    let isolated_environment_state = Arc::new(TestEnvironmentStateService::default());
    let isolated_executor = start_with_overrides(
        deps,
        &isolated_context,
        TestExecutorOverrides {
            environment_state_service: Some(isolated_environment_state.clone()),
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(isolated_executor.native_test_helper_effect_count(), 0);
    let isolated_caller_component = isolated_executor
        .component_dep(&isolated_context.default_environment_id, caller)
        .store()
        .await?;
    isolated_environment_state.set_tool_deployment(
        isolated_context.default_environment_id,
        isolated_caller_component.id,
        isolated_caller_component.revision,
        Some(native_deployment_state(
            isolated_context.account_id,
            "ToolStreamingCaller",
            streaming,
            native_test_tool_metadata(),
        )),
    );
    isolated_executor
        .invoke_and_await_agent(
            &isolated_caller_component,
            &agent_key!("ToolStreamingCaller", "isolated-native-runtime"),
            "native_modes_stream_cancel_overlap",
            data_value!(),
        )
        .await?;
    assert_eq!(isolated_executor.native_test_helper_effect_count(), 1);
    assert_eq!(executor.native_test_helper_effect_count(), helper_effects);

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
    assert_eq!(
        count, "5",
        "completed replay must not repeat native effects"
    );
    assert_eq!(executor.native_test_helper_effect_count(), helper_effects);
    assert!(environment_state.tool_deployment_calls() >= 5);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn native_incomplete_replay_rejects_attachment_upgrade_without_fencing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::attachment::{ToolAttachmentControl, ToolAttachmentTerminal};
    use golem_worker_executor_test_utils::NativeReplayUpgradeProbe;
    const POOL: u64 = 128 * 1024 * 1024;
    const OUTPUT: u64 = 8 * 1024 * 1024;
    let _pressure = ATTACHMENT_PRESSURE_TEST_PERMIT.acquire().await.unwrap();
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let probe = Arc::new(NativeReplayUpgradeProbe::default());
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".to_string();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            native_tool_metadata: Some(streaming.clone()),
            native_replay_upgrade_probe: Some(probe.clone()),
            configure: Some(Arc::new(|config| {
                config.limits.max_tool_attachment_bytes = 2 * OUTPUT as usize;
                config.memory.system_memory_override = Some(POOL);
                config.memory.worker_memory_ratio = 1.0;
                config.memory.component_size_coefficient = 0.0;
                config.memory.acquire_retry_delay = std::time::Duration::from_millis(25);
            })),
            ..Default::default()
        },
    )
    .await?;
    let caller = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let memory = executor
        .component_dep(&context.default_environment_id, large_dynamic_memory)
        .store()
        .await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller.id,
        caller.revision,
        Some(native_deployment_state(
            context.account_id,
            "ToolStreamingCaller",
            streaming,
            native_test_tool_metadata(),
        )),
    );
    let agent = agent_key!("ToolStreamingCaller", "native-upgrade-rejection");
    let worker = executor.start_agent(&caller.id, agent.clone()).await?;
    let owned = worker.clone();
    let invocation = executor.invoke_and_await_agent(
        &caller,
        &agent,
        "native_replay_upgrade_rejection",
        data_value!(),
    );
    let recover = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            probe.original_ready.notified(),
        )
        .await?;
        let active = executor.active_entity_metadata(&owned).await.unwrap();
        let operation = active.tool_operations.operations.first().unwrap();
        let start = operation.start_index.unwrap();
        for output in [
            operation.stdout.as_ref().unwrap(),
            operation.stderr.as_ref().unwrap(),
        ] {
            assert_eq!(output.buffered_bytes as u64, OUTPUT);
            assert_eq!(output.delivered_bytes, 0);
            assert_eq!(output.capacity_bytes as u64, 2 * OUTPUT);
            assert!(!output.terminal_selected);
        }
        executor.commit_oplog(&worker.agent_id).await?;
        let original = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let writes = original
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name
                        == "golem::tool::streams::tool-output-writer::write" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(writes.len(), 2);
        assert!(!original.iter().any(
            |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start)
        ));
        for write in &writes {
            let response = original
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) if end.start_index == *write => {
                        end.response.as_ref()
                    }
                    _ => None,
                })
                .expect("accepted native write End");
            let response = golem_common::model::oplog::HostResponseToolAttachmentWrite::from_value(
                response.value(),
            )?;
            assert!(matches!(
                response.outcome,
                golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteOutcome::Accepted
            ));
        }
        executor.simulated_crash(&worker).await?;
        executor.resume(&worker, true).await?;
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            probe.replay_ready.notified(),
        )
        .await?;
        let owner_memory = executor.worker_memory_requirement(&owned).await?;
        let pressure_agent = agent_key!("LargeDynamicMemoryAgent", "native-upgrade-pressure");
        let pressure_worker = executor
            .start_agent(&memory.id, pressure_agent.clone())
            .await?;
        let pressure_owned = pressure_worker.clone();
        let initial = executor.worker_memory_requirement(&pressure_owned).await?;
        let growth = POOL
            .checked_sub(owner_memory + initial + 12 * 1024 * 1024)
            .expect("pressure calibration headroom")
            / (1024 * 1024);
        assert!(growth > 0);
        executor
            .invoke_agent(
                &memory,
                &pressure_agent,
                "run_with_memory_and_work",
                data_value!(growth, 120_000_u64),
            )
            .await?;
        let pressure_memory = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let current = executor.worker_memory_requirement(&pressure_owned).await?;
                if current + owner_memory + 2 * OUTPUT > POOL {
                    return Ok::<_, anyhow::Error>(current);
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        assert!(
            pressure_memory + owner_memory + OUTPUT <= POOL,
            "each output fits but both do not"
        );
        assert_eq!(
            executor.get_worker_metadata(&pressure_worker).await?.status,
            AgentStatus::Running
        );
        probe.release_replay.notify_one();
        Ok::<_, anyhow::Error>((start, writes))
    };
    let (result, (start, writes)) = tokio::try_join!(invocation, recover)?;
    assert_eq!(
        result.into_typed::<Vec<String>>()?,
        [
            "resource-exhausted",
            "stdout-resource-exhausted",
            "stderr-resource-exhausted"
        ]
    );
    assert_eq!(probe.reconstructed_prefixes.load(Ordering::SeqCst), 1);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    let ends = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == start => {
                Some((entry.oplog_index, end.response.as_ref().unwrap()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ends.len(), 1);
    let terminal = PublicToolOperationTerminal::from_value(ends[0].1.value())?;
    assert_eq!(
        terminal.body_execution,
        SerializableEntityBodyExecution::Executed
    );
    assert!(matches!(
        terminal.result,
        Err(SerializableToolRpcError::ResourceExhausted(_))
    ));
    let controls = |entries: &[golem_common::model::oplog::OplogEntry]| {
        entries
            .iter()
            .enumerate()
            .filter_map(|(offset, entry)| match entry {
                golem_common::model::oplog::OplogEntry::ToolAttachmentControl {
                    entity_parent_start_index: Some(parent),
                    attachment,
                    transition:
                        ToolAttachmentControl::TerminalSelected(
                            ToolAttachmentTerminal::HostResourceExhausted,
                        ),
                    ..
                } if *parent == start => {
                    Some((OplogIndex::from_u64(offset as u64 + 1), *attachment))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let original_controls = controls(&executor.stored_oplog(&worker.agent_id).await);
    assert_eq!(original_controls.len(), 2);
    assert_ne!(original_controls[0].1, original_controls[1].1);
    assert!(
        original_controls
            .iter()
            .all(|(index, _)| *index > ends[0].0)
    );
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::task::yield_now().await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    executor.resume(&worker, true).await?;
    let replay_probe = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(&caller, &agent, "replay_probe", data_value!()),
    )
    .await??;
    assert_eq!(replay_probe.into_typed::<String>()?, "replayed");
    assert_eq!(probe.reconstructed_prefixes.load(Ordering::SeqCst), 2);
    assert_eq!(
        controls(&executor.stored_oplog(&worker.agent_id).await),
        original_controls
    );
    let replayed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        !replayed
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    assert_eq!(replayed.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start)).count(), 1);
    assert_eq!(
        replayed
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.function_name
                        == "golem::tool::streams::tool-output-writer::write" =>
                    Some(entry.oplog_index),
                _ => None,
            })
            .collect::<Vec<_>>(),
        writes
    );
    Ok(())
}

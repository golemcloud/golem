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
    ATTACHMENT_ACQUIRE_RETRY_DELAY, ATTACHMENT_PRESSURE_TEST_PERMIT, CALLER_AGENT_TYPE,
    ENTITY_INVOKE_FN, RUST_MIDDLEWARE_RECORDED_NAME, ReorderedToolActivationService,
    RustProviderFixture, SUSPEND_CHECK_INTERVAL, StreamEvidence, TOOL_OUTPUT_WRITE_FN,
    assert_cancelled_open_call_history, assert_evidence, describe_public_entry,
    empty_middleware_parameters, extracted_metadata, install_middleware_chain, is_start_of,
    native_deployment_state, native_streaming_definition, nearest_entity_body,
    parameterized_middleware_parameters, rust_provider_deployment, start_held_websocket_peer,
    start_with_agent_sockets, wait_for_active_tool_operations,
    wait_for_promise_checkpoint_to_await,
};
use super::*;
use axum::routing::MethodRouter;
use golem_common::model::InterruptKind;
use golem_common::model::agent::{AgentConfigEntryDto, ParsedAgentKey};
use golem_common::model::agent_config::CanonicalAgentConfigPath;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::attachment::{ToolAttachmentControl, ToolAttachmentTerminal};
use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteOutcome;
use golem_common::model::oplog::payload::types::{
    RecordedToolResult, SerializableToolOperationTerminal,
};
use golem_common::model::oplog::{HostResponse, HostResponseToolAttachmentWrite};
use golem_mcp_import::transport::PROTOCOL_VERSION;
use golem_service_base::clients::registry::McpRuntimeCredential;
use golem_test_framework::dsl::{AgentResult, assert_pending_for, poll_until, spin_until};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, Count, Forbid, OplogRules, OplogView, Terminals};
use golem_worker_executor_test_utils::{
    NativeReplayUpgradeProbe, ReplayAdmissionGateHandle, RpcCheckpoint, Teardown,
};
use serde_json::{Value, json};
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use test_r::{test, timeout};
use tokio::sync::{mpsc, oneshot};

/// The Rust provider's tool that the middleware probes run through.
const MIDDLEWARE_PROBE_TOOL: &str = "middleware-probe";
const MCP_CALL_FN: &str = "golem::tool::mcp::call";
const WEBSOCKET_RECEIVE_FN: &str = "golem:websocket/client::receive";
const WEBSOCKET_RECEIVE_WITH_TIMEOUT_FN: &str = "golem:websocket/client::receive-with-timeout";
const INVOCATION_REJECTED_FN: &str = "golem::tool::internal::invocation-rejected";

/// How long a test watches a future that a gate it holds keeps pending, such as a producer
/// gate that hides a typed stream from its consumer.
const PRODUCER_GATE_WINDOW: Duration = Duration::from_millis(200);
/// How long a test waits for the result of a tool call whose body is cancelled.
const CANCELLED_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the replayed caller must not claim its receive while the body's receive is held.
const CLAIM_ORDER_WINDOW: Duration = Duration::from_secs(5);
/// How long the native veto test watches the executing native tool keep its owner loaded.
const VETO_WINDOW: Duration = Duration::from_secs(3);
/// How often the native veto test samples the owner during [`VETO_WINDOW`].
const VETO_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
/// How long the native veto test waits for the native tool to perform its effect.
const NATIVE_EFFECT_TIMEOUT: Duration = Duration::from_secs(10);
const NATIVE_EFFECT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// How long the native veto test waits for its owner to suspend and unload.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the native veto test waits for the result after the owner's long timer.
const NATIVE_TIMER_TIMEOUT: Duration = Duration::from_secs(45);
/// The memory pool of the native attachment-upgrade test.
const ATTACHMENT_POOL_BYTES: u64 = 128 * 1024 * 1024;
/// The size of each output of the native attachment-upgrade test.
const NATIVE_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

/// The values the MCP upstream receives in a cancelled-MCP-body run, in order.
const CANCELLED_MCP_REQUESTS: [&str; 3] = [
    "middleware(cancelled)-first",
    "middleware(cancelled)-second",
    "middleware(cancelled)-pending",
];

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

/// Invokes `replay_probe` on `agent` and returns its result.
async fn replay_probe(
    executor: &TestWorkerExecutor,
    caller: &ComponentDto,
    agent: &ParsedAgentKey,
) -> anyhow::Result<String> {
    executor
        .invoke_and_await_agent(caller, agent, "replay_probe", data_value!())
        .await?
        .into_typed()
}

/// Asserts that `replayed` starts with the oplog indexes of `recorded`.
fn assert_kept_history(
    recorded: &[PublicOplogEntryWithIndex],
    replayed: &[PublicOplogEntryWithIndex],
    what: impl std::fmt::Display,
) {
    assert_eq!(
        replayed[..recorded.len()]
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        recorded
            .iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        "{what}"
    );
}

/// After the first `replay_probe` that follows a restart: invokes a second `replay_probe`, which
/// starts only after the first one settled, then checks that the first invocation after
/// `history` settled, that the replay kept `history`, and that no positional entry follows that
/// settlement. Returns the oplog.
async fn assert_fresh_probe_settled(
    executor: &TestWorkerExecutor,
    caller: &ComponentDto,
    agent: &ParsedAgentKey,
    worker: &OwnedAgentId,
    history: &[PublicOplogEntryWithIndex],
    restart: u32,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    let fresh = history.len();
    // The next invocation starts only after the fresh one settled, so once a second probe
    // returns, the fresh invocation's `AgentInvocationSettled` is in the oplog.
    let next = replay_probe(executor, caller, agent).await?;
    assert_eq!(next, "replayed");
    let oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    assert!(
        fresh_invocation_settled(&oplog[fresh..]).is_some(),
        "the fresh invocation settled before the next one started (restart {restart})"
    );
    assert_kept_history(
        history,
        &oplog,
        format!("the replay kept the recorded history (restart {restart})"),
    );
    let settled = fresh_invocation_settled(&oplog[fresh..]).unwrap();
    OplogRules::of(&oplog)
        .no_entries_after_index(settled, Forbid::START_END_CANCELLED)
        .check();
    Ok(oplog)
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
    entries
        .invocation(&invocation_id)
        .settled
        .first()
        .map(|entry| entry.oplog_index)
}

/// The index of the `Start` of the only `Cancelled` of `oplog`.
fn single_cancelled_start(oplog: &[PublicOplogEntryWithIndex]) -> OplogIndex {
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
    cancelled[0]
}

/// Serves `handler` on `/mcp`. Dropping the server takes the upstream offline.
async fn serve_mcp_upstream(handler: MethodRouter) -> anyhow::Result<LocalHttpServer> {
    LocalHttpServer::serve(Router::new().route("/mcp", handler)).await
}

/// The `tools/call` result of `request` whose text is `stdout:{value}` and whose structured
/// content is `leaf({value})`.
fn mcp_tool_result(request: &Value, value: &str) -> axum::Json<Value> {
    axum::Json(json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "content": [{"type": "text", "text": format!("stdout:{value}")}],
            "structuredContent": {"evidence": format!("leaf({value})")}
        }
    }))
}

/// Removes the tools, bindings and middleware chains of `deployment`, and imports only the
/// `/mcp` endpoint of `upstream`.
fn import_only_mcp_upstream(deployment: &mut ToolDeploymentState, upstream: &LocalHttpServer) {
    deployment.registered_tools.clear();
    deployment.tool_bindings.clear();
    deployment.tool_middleware_chains.clear();
    deployment.mcp_imports = vec![McpImport {
        url: upstream.url("/mcp"),
        auth: None,
        security_scheme: None,
        prefix: None,
        include: None,
        exclude: None,
        version: None,
    }];
}

/// Makes the environment observe the upstream tool `upstream-probe`, projected as `tool_name`,
/// with no credential.
fn observe_upstream_probe(fixture: &RustProviderFixture, tool_name: &str) -> anyhow::Result<()> {
    let source = McpImportSource {
        environment_id: fixture.context.default_environment_id,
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
        tool_name,
        Limits::default(),
    )
    .map_err(anyhow::Error::msg)?;
    fixture.environment_state.set_mcp_observation(
        source.clone(),
        Ok(McpImportObservation {
            source: source.clone(),
            protocol_version: PROTOCOL_VERSION.to_string(),
            tools: vec![projected],
            diagnostics: Vec::new(),
        }),
    );
    let mut credential_source = source;
    credential_source.upstream_tool_name = "upstream-probe".to_string();
    fixture.environment_state.set_mcp_credential(
        credential_source,
        McpRuntimeCredential {
            credential: None,
            oauth_grant_generation: None,
        },
    );
    Ok(())
}

/// An installation of `definition` at its version, with empty parameters and no account, key
/// scopes or filesystem access of its own.
fn default_installation(definition: &ToolMiddleware) -> ToolMiddlewareInstallation {
    ToolMiddlewareInstallation {
        name: ToolMiddlewareName::try_from(definition.name.as_str()).unwrap(),
        version: Some(definition.version.clone()),
        parameters: NormalizedJsonValue::new(json!({})),
        account: None,
        secret_keys_readable: None,
        secret_keys_revealable: None,
        filesystem_access: ToolFilesystemAccess::Unset,
    }
}

/// A provider promise checkpoint whose HTTP announcement stays pending until the test releases
/// it.
struct HeldPromiseCheckpoint {
    promise: PromiseCheckpoint,
    release: oneshot::Sender<()>,
}

impl HeldPromiseCheckpoint {
    fn release(self) -> anyhow::Result<()> {
        self.release
            .send(())
            .map_err(|_| anyhow::anyhow!("the held `{}` request was dropped", self.promise.name))
    }
}

/// A promise-checkpoint server that keeps each announcement's HTTP request pending until the
/// test releases its [`HeldPromiseCheckpoint`], so the component waits in the request, not in a
/// promise wait that can unload the owner. Dropping it stops the server.
struct HeldPromiseCheckpointServer {
    server: LocalHttpServer,
    arrivals: mpsc::UnboundedReceiver<HeldPromiseCheckpoint>,
}

impl HeldPromiseCheckpointServer {
    async fn start() -> anyhow::Result<Self> {
        let (sender, arrivals) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/{name}",
            post(move |Path(name): Path<String>, body: Bytes| {
                let arrivals = sender.clone();
                async move {
                    let (release, wait) = oneshot::channel();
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
        Ok(Self {
            server: LocalHttpServer::serve(app).await?,
            arrivals,
        })
    }

    /// `{prefix}_PROMISE_CHECKPOINT_PORT`, which points a component at this server.
    fn agent_env(&self, prefix: &str) -> HashMap<String, String> {
        HashMap::from([(
            format!("{prefix}_PROMISE_CHECKPOINT_PORT"),
            self.server.port().to_string(),
        )])
    }

    /// Waits up to [`SETTLE_TIMEOUT`] for the next held checkpoint, and asserts that it is
    /// `expected`.
    async fn reach(&mut self, expected: &str) -> anyhow::Result<HeldPromiseCheckpoint> {
        let arrival = tokio::time::timeout(SETTLE_TIMEOUT, self.arrivals.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for `{expected}` checkpoint"))?
            .ok_or_else(|| anyhow::anyhow!("checkpoint server stopped before `{expected}`"))?;
        assert_eq!(arrival.promise.name, expected);
        Ok(arrival)
    }

    /// A held checkpoint already reported, if any.
    fn try_next(&mut self) -> Option<HeldPromiseCheckpoint> {
        self.arrivals.try_recv().ok()
    }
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
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let executor = &fixture.executor;
    let mut deployment = fixture.provider_deployment();
    let definition = fixture
        .provider_metadata
        .tool_middlewares
        .iter()
        .find(|d| d.name == "nested-trap-isolation")
        .expect("the provider exports `nested-trap-isolation`");
    install_middleware_chain(
        &mut deployment,
        &AgentTypeName(CALLER_AGENT_TYPE.to_string()),
        &ToolName::try_from(MIDDLEWARE_PROBE_TOOL).unwrap(),
        &fixture.provider,
        &fixture.provider_metadata.tool_middlewares,
        vec![(
            definition.name.as_str(),
            empty_middleware_parameters(definition),
        )],
    );
    fixture.deploy(deployment);
    let checkpoints = CrashCheckpointServer::start().await?;
    let mut promises = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "nested-trap-isolation");
    let worker = executor
        .start_agent_with(
            &fixture.caller.id,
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
            &fixture.caller,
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
                .complete_promise_at(&worker, admitted.oplog_index)
                .await?;
        }
        let result: String = within(SETTLE_TIMEOUT, format!("the {mode} probe"), call)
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
        if let Some(active) = executor.active_entity_metadata(&worker).await {
            assert!(active.tool_operations.operations.is_empty());
            assert_eq!(active.lane.active_invocation_count, 0);
            assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
        }
    }
    executor.simulated_crash(&worker).await?;
    let fresh: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "collect_capable",
            data_value!("/nested-after-reconstruction", b"healthy".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh.completion, "ok");
    assert_eq!(fresh.output, b"healthy");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "the oplog records no error"
    );
    let starts = oplog
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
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
    }
    OplogRules::of(&oplog)
        .calls(Calls::named(ENTITY_INVOKE_FN))
        .each_has(Terminals::exactly(1))
        .check();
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
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let middleware = fixture
        .store_middleware(deps, "golem-it:tool-streaming-rust-middleware")
        .await?;
    fixture.deploy(fixture.provider_deployment());
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-chain-dispatch");
    let worker_id = fixture
        .executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;

    assert_uploaded_middleware_stays_uninstalled(&fixture, &agent_id).await?;

    let agent_type = AgentTypeName(CALLER_AGENT_TYPE.to_string());
    let universal = middleware.definition("streaming-universal-pass-through");
    let streaming_pass_through = middleware.definition("streaming-monomorphic-pass-through");
    let transform = middleware.definition("streaming-transform");
    let parameterized = middleware.definition("streaming-parameterized");
    let mut deployment = fixture.provider_deployment();
    install_middleware_chain(
        &mut deployment,
        &agent_type,
        &ToolName::try_from(MIDDLEWARE_PROBE_TOOL).unwrap(),
        &middleware.component,
        &middleware.metadata.tool_middlewares,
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
    install_middleware_chain(
        &mut deployment,
        &agent_type,
        &ToolName::try_from("streaming").unwrap(),
        &middleware.component,
        &middleware.metadata.tool_middlewares,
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
    fixture.deploy(deployment);
    fixture.executor.simulated_crash(&worker_id).await?;

    assert_chain_dispatches_in_all_modes(&fixture, &agent_id).await?;
    assert_each_layer_executes_once(&fixture, &agent_id, &worker_id).await?;

    let short_circuit = middleware.definition("streaming-short-circuit");
    let mut redeployed = fixture.provider_deployment();
    install_middleware_chain(
        &mut redeployed,
        &agent_type,
        &ToolName::try_from(MIDDLEWARE_PROBE_TOOL).unwrap(),
        &middleware.component,
        &middleware.metadata.tool_middlewares,
        vec![(
            short_circuit.name.as_str(),
            empty_middleware_parameters(short_circuit),
        )],
    );
    fixture.deploy(redeployed);
    fixture.executor.simulated_crash(&worker_id).await?;
    assert_redeployed_short_circuit_applies(&fixture, &agent_id).await?;
    Ok(())
}

/// Middleware metadata that a component upload discovers does not install itself.
async fn assert_uploaded_middleware_stays_uninstalled(
    fixture: &RustProviderFixture,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let uninstalled: Vec<String> = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
            "middleware_probe_modes",
            data_value!("uninstalled"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        uninstalled,
        [
            "leaf(sync-uninstalled)",
            "detached-native-call-started",
            "leaf(async-uninstalled)",
        ],
        "uploaded discoverable middleware metadata must not install itself"
    );
    Ok(())
}

/// The installed chain dispatches in every call mode with its typed parameters, and the byte
/// stream passes the streaming chain.
async fn assert_chain_dispatches_in_all_modes(
    fixture: &RustProviderFixture,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let results: Vec<String> = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
            "middleware_probe_modes",
            data_value!("dispatch"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        results,
        [
            "transform-out(leaf(typed-prefix[first,second](transform-in(sync-dispatch))))",
            "detached-native-call-started",
            "transform-out(leaf(typed-prefix[first,second](transform-in(async-dispatch))))",
        ]
    );
    let stream_input = b"middleware-byte-stream-parity".to_vec();
    let streamed: StreamEvidence = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
            "collect",
            data_value!("marker-echo", stream_input.clone(), 5_u32),
        )
        .await?
        .into_typed()?;
    let mut expected_output = b"marker:".to_vec();
    expected_output.extend_from_slice(&stream_input);
    assert_evidence(
        &streamed,
        &expected_output,
        stream_input.len().div_ceil(5) as u32,
        stream_input.len() as u64,
    );
    Ok(())
}

/// Three provider calls through two middleware layers each execute exactly once, whichever
/// terminal each of them reaches.
async fn assert_each_layer_executes_once(
    fixture: &RustProviderFixture,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let starts_before_terminal_rows = executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .starts_of(ENTITY_INVOKE_FN)
        .len();
    let terminal_rows: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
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
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .starts_of(ENTITY_INVOKE_FN)
        .len();
    assert_eq!(
        starts_after_terminal_rows - starts_before_terminal_rows,
        9,
        "three provider calls through two middleware layers must each execute exactly once"
    );
    if let Some(active) = executor.active_entity_metadata(worker_id).await {
        assert!(active.tool_operations.operations.is_empty());
    }
    Ok(())
}

/// After a redeployment and a crash, the redeployed short-circuit chain replaces the old one.
async fn assert_redeployed_short_circuit_applies(
    fixture: &RustProviderFixture,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let after_redeployment: Vec<String> = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            agent_id,
            "middleware_probe_modes",
            data_value!("redeployed"),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        after_redeployment,
        [
            "short(sync-redeployed)",
            "detached-native-call-started",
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
    let requests = Arc::new(Mutex::new(Vec::<(Value, String)>::new()));
    let (pending_started, mut pending_started_rx) = mpsc::unbounded_channel();
    let upstream = serve_mcp_upstream(post({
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
                mcp_tool_result(&body, value)
            }
        }
    }))
    .await?;

    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let middleware = fixture
        .store_middleware(deps, "golem-it:tool-streaming-rust-middleware-mcp")
        .await?;
    let transform = middleware.definition("streaming-universal-transform-input");
    let fanout = middleware.definition("streaming-universal-mcp-fanout");
    let mut deployment = fixture.provider_deployment();
    middleware.install(
        &mut deployment,
        MIDDLEWARE_PROBE_TOOL,
        &["streaming-universal-transform-input"],
    );
    import_only_mcp_upstream(&mut deployment, &upstream);
    deployment.tool_middleware_configuration.universal = vec![
        default_installation(transform),
        default_installation(fanout),
    ];
    fixture.deploy(deployment);
    observe_upstream_probe(&fixture, MIDDLEWARE_PROBE_TOOL)?;

    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "dynamic-mcp-middleware");
    let worker_id = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints.agent_env("MIDDLEWARE"),
            Vec::new(),
        )
        .await?;
    let call = fixture.executor.spawn_invoke_and_await(
        &fixture.caller,
        &agent_id,
        "dynamic_mcp_chain_probe",
        data_value!("acceptance"),
    );
    let checkpoint = checkpoints.reach("mcp-pending-admitted").await?;
    within(
        SETTLE_TIMEOUT,
        "the pending MCP request",
        pending_started_rx.recv(),
    )
    .await?
    .expect("pending MCP request was observed");
    fixture
        .executor
        .complete_promise_at(&worker_id, checkpoint.oplog_index)
        .await?;
    let result = call.await??.into_typed::<Vec<String>>()?;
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
            .collect::<BTreeSet<_>>()
            .len(),
        3,
        "each underlying start needs a distinct idempotency key"
    );

    drop(upstream);
    fixture.environment_state.clear_mcp_observations();
    fixture.environment_state.clear_mcp_credentials();
    fixture.undeploy();
    fixture.executor.simulated_crash(&worker_id).await?;
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    replay_probe(&fixture.executor, &fixture.caller, &agent_id).await?;
    assert_eq!(
        requests.lock().unwrap().len(),
        3,
        "completed Host-leaf replay repeated the MCP effect"
    );
    assert_eq!(
        fixture.environment_state.mcp_observation_requests().len(),
        1
    );
    assert_eq!(fixture.environment_state.mcp_credential_requests().len(), 3);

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
    let live = run_live_cancelled_mcp_body(last_unique_id, deps, provider, caller).await?;
    replay_cancelled_mcp_body_twice(live).await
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
    let live = run_live_cancelled_mcp_body(last_unique_id, deps, provider, caller).await?;
    revert_and_resume_cancelled_mcp_body(live).await
}

/// The agent of a cancelled-MCP-body run after its live run, with the servers it uses.
struct LiveCancelledMcpBody {
    fixture: RustProviderFixture,
    upstream: LocalHttpServer,
    checkpoints: PromiseCheckpointServer,
    /// The values the MCP upstream received, in order.
    requests: Arc<Mutex<Vec<String>>>,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    /// The oplog after the live run.
    live: Vec<PublicOplogEntryWithIndex>,
}

/// Runs `dynamic_mcp_chain_probe` live: the middleware cancels the tool body whose MCP call the
/// upstream holds, and returns the completed underlying call.
async fn run_live_cancelled_mcp_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
) -> anyhow::Result<LiveCancelledMcpBody> {
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let (pending_started, mut pending_started_rx) = mpsc::unbounded_channel();
    let upstream = serve_mcp_upstream(post({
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
                mcp_tool_result(&body, &value)
            }
        }
    }))
    .await?;

    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let middleware = fixture
        .store_middleware(
            deps,
            "golem-it:tool-streaming-rust-middleware-cancelled-mcp",
        )
        .await?;
    let transform = middleware.definition("streaming-universal-transform-input");
    let fanout = middleware.definition("streaming-universal-mcp-fanout");
    let mut deployment = fixture.provider_deployment();
    middleware.install(
        &mut deployment,
        MIDDLEWARE_PROBE_TOOL,
        &["streaming-universal-transform-input"],
    );
    import_only_mcp_upstream(&mut deployment, &upstream);
    deployment.tool_middleware_configuration.universal = [transform, fanout]
        .into_iter()
        .map(default_installation)
        .collect();
    fixture.deploy(deployment);
    observe_upstream_probe(&fixture, MIDDLEWARE_PROBE_TOOL)?;

    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "cancelled-mcp-body");
    let worker_id = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints.agent_env("MIDDLEWARE"),
            Vec::new(),
        )
        .await?;
    let call = fixture.executor.spawn_invoke_and_await(
        &fixture.caller,
        &agent_id,
        "dynamic_mcp_chain_probe",
        data_value!("cancelled"),
    );
    // The middleware cancels the pending tool invocation when this checkpoint's promise
    // completes, and the server holds its `tools/call` until then.
    let checkpoint = checkpoints.reach("mcp-pending-admitted").await?;
    within(
        SETTLE_TIMEOUT,
        "the pending MCP request",
        pending_started_rx.recv(),
    )
    .await?
    .expect("the pending MCP request reached the server");
    fixture
        .executor
        .complete_promise_at(&worker_id, checkpoint.oplog_index)
        .await?;
    let result = call.await??.into_typed::<Vec<String>>()?;
    assert_eq!(
        result,
        [
            "leaf(middleware(cancelled)-second)",
            "stdout:middleware(cancelled)-second"
        ],
        "the middleware returns the completed underlying call"
    );

    assert_eq!(*requests.lock().unwrap(), CANCELLED_MCP_REQUESTS);
    let live = fixture
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    assert_cancelled_mcp_body_history(&live);
    Ok(LiveCancelledMcpBody {
        fixture,
        upstream,
        checkpoints,
        requests,
        agent_id,
        worker_id,
        live,
    })
}

/// Two executor restarts replay the complete history of the live run; after each, a fresh
/// invocation runs live and settles without calling the MCP upstream again.
async fn replay_cancelled_mcp_body_twice(live: LiveCancelledMcpBody) -> anyhow::Result<()> {
    let LiveCancelledMcpBody {
        mut fixture,
        upstream,
        checkpoints,
        requests,
        agent_id,
        worker_id,
        live,
    } = live;
    let mut history = live;
    for restart in 1..=2 {
        fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
        let probe = replay_probe(&fixture.executor, &fixture.caller, &agent_id).await?;
        assert_eq!(probe, "replayed");
        let oplog = assert_fresh_probe_settled(
            &fixture.executor,
            &fixture.caller,
            &agent_id,
            &worker_id,
            &history,
            restart,
        )
        .await?;
        assert_eq!(
            *requests.lock().unwrap(),
            CANCELLED_MCP_REQUESTS,
            "replaying the cancelled body called the MCP server again (restart {restart})"
        );
        assert_cancelled_mcp_body_history(&oplog);
        history = oplog;
    }

    drop(fixture);
    drop(upstream);
    drop(checkpoints);
    Ok(())
}

/// Reverts the live run to [`cancelled_mcp_body_cut`] and restarts the executor, so the resumed
/// middleware cancels the incomplete body live; a second restart replays the resumed history.
async fn revert_and_resume_cancelled_mcp_body(live: LiveCancelledMcpBody) -> anyhow::Result<()> {
    let LiveCancelledMcpBody {
        mut fixture,
        upstream,
        checkpoints,
        requests,
        agent_id,
        worker_id,
        live,
    } = live;
    for entry in &live {
        eprintln!(
            "CANCELLED_MCP_BODY_RECORDED {} {}",
            entry.oplog_index,
            describe_public_entry(&entry.entry)
        );
    }
    let cut = cancelled_mcp_body_cut(&live);
    eprintln!("CANCELLED_MCP_BODY_CUT {cut}");
    fixture
        .executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
        )
        .await?;
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let probe = replay_probe(&fixture.executor, &fixture.caller, &agent_id).await?;
    assert_eq!(probe, "replayed");
    let oplog = fixture
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    for entry in oplog.iter().filter(|entry| entry.oplog_index > cut) {
        eprintln!(
            "CANCELLED_MCP_BODY_RESUMED {} {}",
            entry.oplog_index,
            describe_public_entry(&entry.entry)
        );
    }
    assert_eq!(
        *requests.lock().unwrap(),
        CANCELLED_MCP_REQUESTS,
        "the resumed middleware called the MCP server again"
    );
    let retained = retained_after_revert(&oplog, cut);
    assert_reverted_cancelled_mcp_body_history(&retained);

    // The history that the resumed agent wrote replays too.
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let probe = replay_probe(&fixture.executor, &fixture.caller, &agent_id).await?;
    assert_eq!(probe, "replayed");
    let replayed = fixture
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    assert_kept_history(&oplog, &replayed, "the replay kept the resumed history");
    assert_eq!(
        *requests.lock().unwrap(),
        CANCELLED_MCP_REQUESTS,
        "replaying the resumed history called the MCP server again"
    );
    assert_reverted_cancelled_mcp_body_history(&retained_after_revert(&replayed, cut));
    drop(fixture);
    drop(upstream);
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
                if start.function_name == MCP_CALL_FN && start.parent_start_index == Some(body) =>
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
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::Revert(_)))
        .expect("the oplog records the revert");
    oplog
        .iter()
        .filter(|entry| entry.oplog_index <= cut || entry.oplog_index > revert)
        .cloned()
        .collect()
}

/// The `Start` indexes of the MCP calls whose parent is `body`.
fn mcp_calls_under(oplog: &[PublicOplogEntryWithIndex], body: OplogIndex) -> Vec<OplogIndex> {
    oplog
        .starts_of(MCP_CALL_FN)
        .into_iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.parent_start_index == Some(body))
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// Checks the retained history of `reverted_cancelled_mcp_body_completes_the_retained_invocation`:
/// the entity body is cancelled once; the MCP call that was in flight under it, whose `End` the
/// revert removed, gets no new terminal (it is a `LeaveIncompleteOnDrop` call of a cancelled body);
/// every other `Start` has a terminal; every invocation finishes once.
fn assert_reverted_cancelled_mcp_body_history(oplog: &[PublicOplogEntryWithIndex]) {
    let body = single_cancelled_start(oplog);
    let in_flight = mcp_calls_under(oplog, body);
    assert_eq!(
        in_flight.len(),
        1,
        "one MCP call was in flight under the cancelled body"
    );
    assert!(
        oplog.call(in_flight[0]).terminal_count() <= 1,
        "the in-flight MCP call has at most one terminal"
    );
    OplogRules::of(oplog)
        .calls(Calls::all().except(in_flight[0]))
        .each_has(Terminals::exactly(1))
        .each_invocation_finished(Count::exactly(1))
        .check();
}

/// Checks the settled history of `cancelled_tool_body_with_in_flight_mcp_call_recovers_after_restart`:
/// one entity body is cancelled, once; the MCP call that was in flight under it has one terminal,
/// an `End`; every `Start` has a terminal; every invocation finishes once.
fn assert_cancelled_mcp_body_history(oplog: &[PublicOplogEntryWithIndex]) {
    let body = single_cancelled_start(oplog);
    let body_call = oplog.call(body);
    assert!(
        body_call
            .start
            .is_some_and(|start| is_start_of(&start.entry, ENTITY_INVOKE_FN)),
        "the cancelled Start at {body} is an entity body"
    );
    assert_eq!(
        body_call.terminal_count(),
        1,
        "the cancelled body has one terminal"
    );

    let mcp_calls = oplog
        .starts_of(MCP_CALL_FN)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) => Some((entry.oplog_index, start.parent_start_index)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        mcp_calls.len(),
        3,
        "each MCP call starts once: {mcp_calls:?}"
    );
    let in_flight = mcp_calls_under(oplog, body);
    assert_eq!(
        in_flight.len(),
        1,
        "one MCP call was in flight under the cancelled body: {mcp_calls:?}"
    );
    let in_flight_call = oplog.call(in_flight[0]);
    assert!(
        in_flight_call.ends.len() == 1 && in_flight_call.cancellations.is_empty(),
        "the native MCP body closes its in-flight call with one End: {in_flight_call:?}"
    );

    OplogRules::of(oplog)
        .calls(Calls::all())
        .each_has(Terminals::at_least(1))
        .each_invocation_finished(Count::exactly(1))
        .check();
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
    let peer = start_held_websocket_peer().await;
    let expected_connections =
        BTreeMap::from([("/hold".to_string(), 1), ("/marker".to_string(), 1)]);
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "cancelled-open-receive");
    let worker_id = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain([("WEBSOCKET_HOLD_PORT".to_string(), peer.port.to_string())])
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;

    let CancelledOpenReceive {
        body,
        open_call,
        live,
    } = cancel_body_while_receive_is_open(
        &fixture,
        &mut checkpoints,
        &agent_id,
        &worker_id,
        peer.port,
    )
    .await?;
    assert_eq!(*peer.connections.lock().unwrap(), expected_connections);

    let mut history = live;
    for restart in 1..=2 {
        fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
        let mut gates = (restart == 1).then(|| {
            (
                fixture.executor.gate_next_replay_access_admission(
                    &worker_id.agent_id,
                    "client::receive",
                    ReplayAdmissionStage::BeforeScope,
                ),
                fixture.executor.gate_next_replay_access_admission(
                    &worker_id.agent_id,
                    "client::receive-with-timeout",
                    ReplayAdmissionStage::AfterStart,
                ),
            )
        });
        let mut probe = fixture.executor.invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "replay_probe",
            data_value!(),
        );
        if let Some((body_receive, caller_receive)) = gates.as_mut() {
            hold_body_receive_during_replay(&mut probe, body_receive, caller_receive).await?;
        }
        let probe: String = within(
            CANCELLED_CALL_TIMEOUT,
            format!("the fresh invocation to complete (restart {restart})"),
            probe,
        )
        .await??
        .into_typed()?;
        assert_eq!(probe, "replayed");
        let oplog = assert_fresh_probe_settled(
            &fixture.executor,
            &fixture.caller,
            &agent_id,
            &worker_id,
            &history,
            restart,
        )
        .await?;
        assert_eq!(
            *peer.connections.lock().unwrap(),
            expected_connections,
            "replaying the cancelled body connected again (restart {restart})"
        );
        assert_eq!(
            oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
            0,
            "the replay recorded no error (restart {restart})"
        );
        assert_cancelled_open_call_history(&oplog, body, open_call);
        history = oplog;
    }

    drop(fixture);
    drop(peer);
    drop(checkpoints);
    Ok(())
}

/// The live history of a tool body cancelled while its WebSocket receive was open.
struct CancelledOpenReceive {
    /// The `Start` of the cancelled entity body.
    body: OplogIndex,
    /// The `Start` of the receive that was in flight at the cancellation.
    open_call: OplogIndex,
    live: Vec<PublicOplogEntryWithIndex>,
}

/// Runs `cancel_run_then_receive`: the tool body holds a WebSocket receive at the `open-call-held`
/// checkpoint, the caller cancels it there, then makes a receive of its own.
async fn cancel_body_while_receive_is_open(
    fixture: &RustProviderFixture,
    checkpoints: &mut PromiseCheckpointServer,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    peer_port: u16,
) -> anyhow::Result<CancelledOpenReceive> {
    let executor = &fixture.executor;
    let call = executor.spawn_invoke_and_await(
        &fixture.caller,
        agent_id,
        "cancel_run_then_receive",
        data_value!(
            "open-receive-wait",
            format!("ws://127.0.0.1:{peer_port}/marker")
        ),
    );

    let checkpoint = checkpoints.reach("open-call-held").await?;
    wait_for_promise_checkpoint_to_await(executor, &worker_id.agent_id, &checkpoint).await?;
    let at_checkpoint = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let open_calls = at_checkpoint
        .starts_of(WEBSOCKET_RECEIVE_FN)
        .into_iter()
        .filter(|entry| at_checkpoint.call(entry.oplog_index).terminal_count() == 0)
        .map(|entry| entry.oplog_index)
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
        .complete_promise_at(worker_id, checkpoint.oplog_index)
        .await?;
    let result = within(CANCELLED_CALL_TIMEOUT, "the cancelled tool call", call)
        .await???
        .into_typed::<String>()?;
    assert_eq!(result, "open-call-held:Err(ToolRpcError::Cancelled):None");

    let live = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert_cancelled_open_call_history(&live, body, open_call);
    let body_cancelled = live
        .call(body)
        .cancellations
        .first()
        .map(|entry| entry.oplog_index)
        .expect("the body has a Cancelled");
    let caller_receive = live
        .first_index_of(|entry| is_start_of(entry, WEBSOCKET_RECEIVE_WITH_TIMEOUT_FN))
        .expect("the caller's receive is recorded");
    assert!(
        open_call < body_cancelled && body_cancelled < caller_receive,
        "the caller's receive at {caller_receive} follows the body's Cancelled at \
         {body_cancelled}, which follows the body's open receive at {open_call}"
    );
    Ok(CancelledOpenReceive {
        body,
        open_call,
        live,
    })
}

/// During the first replay, holds the body's receive and checks that the caller does not claim
/// its own receive, which follows the body's `Cancelled`, within [`CLAIM_ORDER_WINDOW`]; then
/// releases the body's receive and lets the caller claim its receive. Fails when `probe`, the
/// fresh invocation that drives the replay, ends first.
async fn hold_body_receive_during_replay<F>(
    probe: &mut F,
    body_receive: &mut ReplayAdmissionGateHandle,
    caller_receive: &mut ReplayAdmissionGateHandle,
) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<AgentResult>> + Unpin,
{
    tokio::select! {
        entered = within(
            SETTLE_TIMEOUT,
            "the replayed body to reach its receive",
            body_receive.entered(),
        ) => {
            entered?;
        }
        result = &mut *probe => anyhow::bail!(
            "the fresh invocation ended before the replayed body reached its receive: \
             {result:?}"
        ),
    }
    tokio::select! {
        entered = tokio::time::timeout(CLAIM_ORDER_WINDOW, caller_receive.entered()) => {
            if entered.is_ok() {
                anyhow::bail!(
                    "the replayed caller claimed its receive, which follows the body's \
                     Cancelled, before the body claimed its in-flight receive"
                );
            }
        }
        result = &mut *probe => anyhow::bail!(
            "the fresh invocation ended while the body's in-flight receive was held: \
             {result:?}"
        ),
    }
    body_receive.release();
    tokio::select! {
        entered = within(
            SETTLE_TIMEOUT,
            "the replayed caller to claim its receive after the body's receive was released",
            caller_receive.entered(),
        ) => {
            entered?;
        }
        result = &mut *probe => anyhow::bail!(
            "the fresh invocation ended before the replayed caller claimed its receive: \
             {result:?}"
        ),
    }
    caller_receive.release();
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
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream = serve_mcp_upstream(post({
        let requests = requests.clone();
        move |axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            async move {
                assert_eq!(body["method"], "tools/call");
                let value = body["params"]["arguments"]["value"]
                    .as_str()
                    .expect("projected string argument");
                requests.lock().unwrap().push(body.clone());
                mcp_tool_result(&body, value)
            }
        }
    }))
    .await?;

    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let middleware = fixture
        .store_middleware(
            deps,
            "golem-it:tool-streaming-rust-middleware-monomorphic-mcp",
        )
        .await?;
    let projection = middleware.definition("streaming-monomorphic-mcp-projection");
    assert!(matches!(
        projection.scope,
        ToolMiddlewareScope::Monomorphic(_)
    ));

    let mut deployment = fixture.provider_deployment();
    deployment.registered_tool_middlewares.insert(
        ToolMiddlewareName::try_from(projection.name.as_str()).unwrap(),
        RegisteredToolMiddleware {
            deployment_revision: deployment.deployment_revision,
            release_id: None,
            definition: projection.clone(),
            provision: ToolProvisionConfig::default(),
            source: ToolMiddlewareSource::Component {
                component_id: middleware.component.id,
                component_revision: middleware.component.revision,
                component_name: ComponentName(RUST_MIDDLEWARE_RECORDED_NAME.to_string()),
            },
            owner_account_id: fixture.context.account_id,
            owner_account_email: AccountEmail::new("middleware@golem"),
            metadata_version: "0.1.0".to_string(),
            metadata_digest: Default::default(),
        },
    );
    import_only_mcp_upstream(&mut deployment, &upstream);
    deployment
        .tool_middleware_configuration
        .agent_bindings
        .entry(AgentTypeName(CALLER_AGENT_TYPE.to_string()))
        .or_default()
        .insert(
            ToolName::try_from(MIDDLEWARE_PROBE_TOOL).unwrap(),
            ToolBindingInput {
                version: None,
                parameters: NormalizedJsonValue::new(json!({})),
                account: None,
                config_keys_readable: ConfigKeyScope::All,
                secret_keys_readable: SecretKeyScope::All,
                secret_keys_revealable: SecretKeyScope::All,
                filesystem_access: ToolFilesystemAccess::Unset,
                middleware: Some(vec![default_installation(projection)]),
                middleware_merge_mode: None,
            },
        );
    fixture.deploy(deployment);
    observe_upstream_probe(&fixture, MIDDLEWARE_PROBE_TOOL)?;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "dynamic-mcp-monomorphic");
    let worker_id = fixture
        .executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let result = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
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

    drop(upstream);
    fixture.environment_state.clear_mcp_observations();
    fixture.environment_state.clear_mcp_credentials();
    fixture.undeploy();
    fixture.executor.simulated_crash(&worker_id).await?;
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    replay_probe(&fixture.executor, &fixture.caller, &agent_id).await?;
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(
        fixture.environment_state.mcp_observation_requests().len(),
        1
    );
    assert_eq!(fixture.environment_state.mcp_credential_requests().len(), 1);

    Ok(())
}

/// Whether `attribution` is that of a root invocation of the `streaming-overlapping`
/// middleware.
fn is_overlap_root(attribution: &PublicOplogEntryAttribution) -> bool {
    matches!(
        attribution,
        PublicOplogEntryAttribution::Entity(context)
            if context.invocation.entity.kind == PublicAgentEntityKind::ToolMiddleware
                && context.invocation.entity.name == "streaming-overlapping"
                && context.ancestors.is_empty()
    )
}

/// Whether `attribution` is that of a `middleware-probe` leaf whose only ancestor is the
/// `streaming-overlapping` middleware invocation at `root`.
fn is_overlap_leaf_of(attribution: &PublicOplogEntryAttribution, root: OplogIndex) -> bool {
    matches!(
        attribution,
        PublicOplogEntryAttribution::Entity(context)
            if context.invocation.entity.kind == PublicAgentEntityKind::Tool
                && context.invocation.entity.name == MIDDLEWARE_PROBE_TOOL
                && context.ancestors.len() == 1
                && context.ancestors[0].entity.kind == PublicAgentEntityKind::ToolMiddleware
                && context.ancestors[0].entity.name == "streaming-overlapping"
                && context.ancestors[0].start_index == root
    )
}

/// Whether `attribution` is that of a `middleware-probe` leaf whose only ancestor starts at
/// `root`. The replay check does not name the ancestor's entity.
fn is_tool_leaf_under(attribution: &PublicOplogEntryAttribution, root: OplogIndex) -> bool {
    matches!(
        attribution,
        PublicOplogEntryAttribution::Entity(context)
            if context.invocation.entity.kind == PublicAgentEntityKind::Tool
                && context.invocation.entity.name == MIDDLEWARE_PROBE_TOOL
                && context.ancestors.len() == 1
                && context.ancestors[0].start_index == root
    )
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
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let executor = &fixture.executor;
    let middleware = fixture
        .store_middleware(deps, "golem-it:tool-streaming-rust-middleware-overlap")
        .await?;
    let mut deployment = fixture.provider_deployment();
    middleware.install(
        &mut deployment,
        MIDDLEWARE_PROBE_TOOL,
        &["streaming-overlapping"],
    );
    fixture.deploy(deployment);
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-overlap");
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let results: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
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
            "detached-native-call-started",
            "overlapping[leaf(overlap-left(async-overlap))|leaf(overlap-right(async-overlap))]",
        ]
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let starts = oplog
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(parameters) => Some((
                entry.oplog_index,
                parameters.parent_start_index,
                &entry.attribution,
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    let roots = starts
        .iter()
        .filter(|(_, _, attribution)| is_overlap_root(attribution))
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
        assert!(
            children
                .iter()
                .all(|(_, _, attribution)| is_overlap_leaf_of(attribution, *root)),
            "each child of the overlap root at {root} is a leaf of it"
        );
    }

    let mut redeployed = fixture.provider_deployment();
    middleware.install(
        &mut redeployed,
        MIDDLEWARE_PROBE_TOOL,
        &["streaming-short-circuit"],
    );
    fixture.deploy(redeployed);
    executor.simulated_crash(&worker_id).await?;
    let after_redeployment: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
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
            "detached-native-call-started",
            "short(async-redeployed)",
        ]
    );
    let replayed_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let replayed_overlap_roots = replayed_oplog
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .filter(|entry| is_overlap_root(&entry.attribution))
        .collect::<Vec<_>>();
    assert_eq!(replayed_overlap_roots.len(), 3);
    for root in replayed_overlap_roots {
        let descendants = replayed_oplog
            .starts_of(ENTITY_INVOKE_FN)
            .into_iter()
            .filter(|entry| is_tool_leaf_under(&entry.attribution, root.oplog_index))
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
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let middleware = fixture
        .store_middleware(deps, "golem-it:tool-streaming-rust-middleware-early-return")
        .await?;
    let mut deployment = fixture.provider_deployment();
    middleware.install(
        &mut deployment,
        MIDDLEWARE_PROBE_TOOL,
        &["streaming-early-return"],
    );
    fixture.deploy(deployment);
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "middleware-early-return");
    fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints.agent_env(""),
            Vec::new(),
        )
        .await?;

    let invocation = fixture.executor.invoke_and_await_agent(
        &fixture.caller,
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
    assert_pending_for(
        &mut invocation.as_mut(),
        PRODUCER_GATE_WINDOW,
        "successful parent completed while its admitted child effect was still blocked",
    )
    .await;
    child.release().expect("release admitted middleware child");
    let result: String = invocation.await?.into_typed()?;
    assert_eq!(result, "early-return(parent)");

    drop(checkpoints);
    Ok(())
}

/// The setup of the typed-output-stream tests: the Rust fixture over an executor whose live
/// stream event broadcast holds one event, the provider's held promise checkpoints and the
/// caller's promise checkpoints.
struct TypedOutputSetup {
    fixture: RustProviderFixture,
    provider_checkpoints: HeldPromiseCheckpointServer,
    caller_checkpoints: PromiseCheckpointServer,
    /// The agent environment that points the caller and the provider at the checkpoint servers.
    env: HashMap<String, String>,
}

impl TypedOutputSetup {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
    ) -> anyhow::Result<Self> {
        let fixture = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides {
                configure: Some(Arc::new(|config| {
                    config.limits.live_stream_event_broadcast_capacity =
                        NonZeroUsize::new(1).unwrap();
                })),
                ..Default::default()
            },
        )
        .await?;
        let provider_checkpoints = HeldPromiseCheckpointServer::start().await?;
        let caller_checkpoints = PromiseCheckpointServer::start().await?;
        let mut env = caller_checkpoints.agent_env("CALLER");
        env.extend(provider_checkpoints.agent_env("PROVIDER"));
        Ok(Self {
            fixture,
            provider_checkpoints,
            caller_checkpoints,
            env,
        })
    }
}

/// The items `consume_typed_output` returns for `label`.
fn typed_output_evidence(label: &str) -> Vec<TypedOutputEvidence> {
    [("first", 11), ("second", 29), ("third", 47)]
        .into_iter()
        .map(|(item, ordinal)| TypedOutputEvidence {
            label: format!("{label}-{item}"),
            ordinal,
        })
        .collect()
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn typed_tool_output_stream_waits_for_its_producer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let TypedOutputSetup {
        fixture,
        mut provider_checkpoints,
        mut caller_checkpoints,
        env,
    } = TypedOutputSetup::start(last_unique_id, deps, provider, caller).await?;
    let executor = &fixture.executor;
    fixture.deploy(fixture.provider_deployment());
    let direct_id = agent_key!(CALLER_AGENT_TYPE, "typed-output-direct");
    let direct_worker = executor
        .start_agent_with(&fixture.caller.id, direct_id.clone(), env, Vec::new())
        .await?;
    let _output = executor.capture_output(&direct_worker).await?;
    let direct_call = executor.spawn_invoke_and_await(
        &fixture.caller,
        &direct_id,
        "consume_typed_output",
        data_value!(false, "direct"),
    );
    let provider = provider_checkpoints
        .reach("typed-output-after-first")
        .await?;
    assert_pending_for(
        &mut Box::pin(caller_checkpoints.recv()),
        PRODUCER_GATE_WINDOW,
        "the caller must not receive the typed stream before its producer completes",
    )
    .await;
    assert!(
        !direct_call.is_finished(),
        "the invocation result must remain hidden while the producer is gated"
    );
    let oplog = executor
        .get_oplog(&direct_worker, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .count("entity Start", Count::at_least(1), |entry| {
            is_start_of(entry, ENTITY_INVOKE_FN)
        })
        .calls(Calls::named(ENTITY_INVOKE_FN))
        .each_has(Terminals::none().ends_only())
        .check();
    executor
        .complete_promise_at(&direct_worker, provider.promise.oplog_index)
        .await?;
    provider
        .release()
        .expect("release direct typed output producer");
    let caller = caller_checkpoints
        .reach("caller-consumed-first-typed-output")
        .await?;
    executor
        .complete_promise_at(&direct_worker, caller.oplog_index)
        .await?;
    let direct: Vec<TypedOutputEvidence> = direct_call.await??.into_typed()?;
    assert_eq!(direct, typed_output_evidence("direct"));
    assert!(provider_checkpoints.try_next().is_none());
    assert!(caller_checkpoints.try_next().is_none());
    drop(provider_checkpoints);
    drop(caller_checkpoints);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn typed_tool_output_stream_through_nonidentity_middleware_survives_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let TypedOutputSetup {
        mut fixture,
        mut provider_checkpoints,
        mut caller_checkpoints,
        env,
    } = TypedOutputSetup::start(last_unique_id, deps, provider, caller).await?;
    let middleware = fixture
        .store_middleware(deps, "golem-it:tool-streaming-rust-middleware-typed-output")
        .await?;
    let mut decorated_deployment = fixture.provider_deployment();
    middleware.install(
        &mut decorated_deployment,
        "typed-output-stream",
        &[
            "streaming-universal-pass-through",
            "streaming-typed-output-projection",
        ],
    );
    fixture.deploy(decorated_deployment);
    let decorated_id = agent_key!(CALLER_AGENT_TYPE, "typed-output-decorated");
    let decorated_worker = fixture
        .executor
        .start_agent_with(&fixture.caller.id, decorated_id.clone(), env, Vec::new())
        .await?;
    let key = IdempotencyKey::fresh();
    let invocation = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &decorated_id,
        &key,
        "consume_typed_output",
        data_value!(true, "decorated"),
    );
    // Held until the end of the test: the restart below abandons its pending request.
    let _provider_gate = provider_checkpoints
        .reach("typed-output-after-first")
        .await?;
    assert_pending_for(
        &mut Box::pin(caller_checkpoints.recv()),
        PRODUCER_GATE_WINDOW,
        "projected output must remain hidden until the inner producer completes",
    )
    .await;
    assert!(!invocation.is_finished());
    let blocked_oplog = fixture
        .executor
        .get_oplog(&decorated_worker, OplogIndex::INITIAL)
        .await?;
    let blocked_entity_starts = blocked_oplog
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(parameters) => {
                Some((entry.oplog_index, parameters.parent_start_index))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(blocked_entity_starts.len(), 3);
    let active = fixture
        .executor
        .active_entity_metadata(&decorated_worker)
        .await
        .expect("streaming caller is active");
    for (start, parent) in &blocked_entity_starts {
        if parent.is_some_and(|parent| {
            blocked_entity_starts
                .iter()
                .any(|(start, _)| *start == parent)
        }) {
            assert_eq!(
                blocked_oplog.call(*start).terminal_count(),
                0,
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
    fixture.executor = fixture
        .executor
        .abort_and_restart(invocation, Teardown::Drop)
        .await?;

    let resumed_call = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &decorated_id,
        &key,
        "consume_typed_output",
        data_value!(true, "decorated"),
    );
    let replayed_provider_gate = provider_checkpoints
        .reach("typed-output-after-first")
        .await?;
    fixture
        .executor
        .complete_promise_at(
            &decorated_worker,
            replayed_provider_gate.promise.oplog_index,
        )
        .await?;
    replayed_provider_gate
        .release()
        .expect("release replayed typed output producer");
    let caller_promise = caller_checkpoints
        .reach("caller-consumed-first-typed-output")
        .await?;
    fixture
        .executor
        .complete_promise_at(&decorated_worker, caller_promise.oplog_index)
        .await?;
    let decorated: Vec<TypedOutputEvidence> = resumed_call.await??.into_typed()?;
    assert_eq!(decorated, typed_output_evidence("decorated"));
    let oplog = fixture
        .executor
        .get_oplog(&decorated_worker, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .calls(Calls::named(ENTITY_INVOKE_FN))
        .count(Count::exactly(3))
        .calls(Calls::named(ENTITY_INVOKE_FN))
        .total(Terminals::exactly(3).ends_only())
        .check();
    assert!(provider_checkpoints.try_next().is_none());
    assert!(caller_checkpoints.try_next().is_none());
    drop(provider_checkpoints);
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
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let mut provider_arrivals = PromiseCheckpointServer::start().await?;
    let mut caller_arrivals = PromiseCheckpointServer::start().await?;
    fixture.deploy(fixture.provider_deployment());
    let agent = agent_key!(CALLER_AGENT_TYPE, "journal-before-tool-end");
    let worker = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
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
    let mut gate = fixture
        .executor
        .gate_next_rpc_commit(&worker.agent_id, RpcCheckpoint::ResultJournal)
        .await;
    let invocation = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &agent,
        &key,
        "consume_typed_output",
        data_value!(false, "journal"),
    );
    gate.committed().await;
    let prefix = fixture.executor.stored_oplog(&worker.agent_id).await;
    let mut journals = Vec::new();
    for (offset, entry) in prefix.iter().enumerate() {
        if let OplogEntry::StreamSession {
            record,
            entity_parent_start_index,
            ..
        } = entry
            && let StreamSessionRecord::RemoteResult(result) = fixture
                .executor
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
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let resumed = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &agent,
        &key,
        "consume_typed_output",
        data_value!(false, "journal"),
    );
    let provider_checkpoint = provider_arrivals.reach("typed-output-after-first").await?;
    wait_for_promise_checkpoint_to_await(&fixture.executor, &worker.agent_id, &provider_checkpoint)
        .await?;
    fixture
        .executor
        .complete_promise_at(&worker, provider_checkpoint.oplog_index)
        .await?;
    let caller_checkpoint = caller_arrivals
        .reach("caller-consumed-first-typed-output")
        .await?;
    wait_for_promise_checkpoint_to_await(&fixture.executor, &worker.agent_id, &caller_checkpoint)
        .await?;
    fixture
        .executor
        .complete_promise_at(&worker, caller_checkpoint.oplog_index)
        .await?;
    let result = resumed.await??.into_typed::<Vec<TypedOutputEvidence>>()?;
    assert_eq!(result, typed_output_evidence("journal"));
    let history = fixture.executor.stored_oplog(&worker.agent_id).await;
    let mut recovered = Vec::new();
    let mut terminals = Vec::new();
    for (offset, entry) in history.iter().enumerate() {
        match entry {
            OplogEntry::StreamSession {
                record,
                entity_parent_start_index,
                ..
            } => {
                if let StreamSessionRecord::RemoteResult(result) = fixture
                    .executor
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
                let HostResponse::EntityInvocation(response) = fixture
                    .executor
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
    let public = fixture
        .executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?;
    assert!(
        !public.call(*entity).ends.is_empty(),
        "the public oplog records the entity's End"
    );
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
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let mut provider_checkpoints = CrashCheckpointServer::start().await?;
    let mut caller_checkpoints = CrashCheckpointServer::start().await?;
    let middleware = fixture
        .store_middleware(
            deps,
            "golem-it:tool-streaming-rust-middleware-typed-output-tcp-restart",
        )
        .await?;
    let mut deployment = fixture.provider_deployment();
    middleware.install(
        &mut deployment,
        "typed-output-stream",
        &[
            "streaming-universal-pass-through",
            "streaming-typed-output-projection",
        ],
    );
    fixture.deploy(deployment);
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "typed-output-tcp-restart");
    let worker_id = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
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
    let invocation = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &agent_id,
        &key,
        "consume_typed_output",
        data_value!(true, "tcp-restart"),
    );
    let provider_gate = provider_checkpoints
        .reach("typed-output-after-first")
        .await?;
    assert_pending_for(
        &mut Box::pin(caller_checkpoints.recv()),
        PRODUCER_GATE_WINDOW,
        "the typed stream must not reach the caller before producer completion",
    )
    .await;
    assert!(!invocation.is_finished());
    let before_crash = fixture
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    let entity_starts = before_crash
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(entity_starts.len(), 3);
    OplogRules::of(&before_crash)
        .calls(Calls::named(ENTITY_INVOKE_FN))
        .each_has(Terminals::none().ends_only())
        .check();

    invocation.abort();
    let _ = invocation.await;
    drop(provider_gate);
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;

    let resumed = fixture.executor.spawn_invoke_and_await_with_key(
        &fixture.caller,
        &agent_id,
        &key,
        "consume_typed_output",
        data_value!(true, "tcp-restart"),
    );
    let replayed_provider_gate = provider_checkpoints
        .reach("typed-output-after-first")
        .await?;
    assert_pending_for(
        &mut Box::pin(caller_checkpoints.recv()),
        PRODUCER_GATE_WINDOW,
        "the replayed typed stream must not reach the caller before producer completion",
    )
    .await;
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
    assert_eq!(result, typed_output_evidence("tcp-restart"));
    let oplog = fixture
        .executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .calls(Calls::at(&entity_starts))
        .total(Terminals::exactly(3).ends_only())
        .check();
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
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    let mut provider_checkpoints = PromiseCheckpointServer::start().await?;
    let mut caller_checkpoints = PromiseCheckpointServer::start().await?;
    let middleware = fixture
        .store_middleware(deps, "golem-it:tool-streaming-rust-middleware-typed-input")
        .await?;
    let plain_deployment = fixture.provider_deployment();
    let mut decorated_deployment = plain_deployment.clone();
    middleware.install(
        &mut decorated_deployment,
        "typed-input-stream",
        &[
            "streaming-universal-pass-through",
            "streaming-typed-input-projection",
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
        fixture.deploy(deployment);
        let agent_id = agent_key!(CALLER_AGENT_TYPE, name);
        let worker_id = fixture
            .executor
            .start_agent_with(
                &fixture.caller.id,
                agent_id.clone(),
                env.clone(),
                Vec::new(),
            )
            .await?;
        let key = IdempotencyKey::fresh();
        let invocation = fixture.executor.spawn_invoke_and_await_with_key(
            &fixture.caller,
            &agent_id,
            &key,
            "produce_typed_input",
            data_value!(decorated),
        );
        let caller_promise = caller_checkpoints
            .reach("typed-input-caller-produced-first")
            .await?;
        wait_for_promise_checkpoint_to_await(
            &fixture.executor,
            &worker_id.agent_id,
            &caller_promise,
        )
        .await?;
        let provider_promise = provider_checkpoints
            .reach("typed-input-provider-consumed-first")
            .await?;
        wait_for_promise_checkpoint_to_await(
            &fixture.executor,
            &worker_id.agent_id,
            &provider_promise,
        )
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
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;

    for (worker_id, caller_promise, provider_promise) in promises {
        fixture
            .executor
            .complete_promise_at(&worker_id, caller_promise.oplog_index)
            .await?;
        fixture
            .executor
            .complete_promise_at(&worker_id, provider_promise.oplog_index)
            .await?;
    }
    for (decorated, agent_id, worker_id, key) in workers {
        let evidence: Vec<TypedInputEvidence> = fixture
            .executor
            .invoke_and_await_agent_with_key(
                &fixture.caller,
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
        let oplog = fixture
            .executor
            .get_oplog(&worker_id, OplogIndex::INITIAL)
            .await?;
        let layers = if decorated { 3 } else { 1 };
        OplogRules::of(&oplog)
            .calls(Calls::named(ENTITY_INVOKE_FN))
            .count(Count::exactly(layers))
            .calls(Calls::named(ENTITY_INVOKE_FN))
            .total(Terminals::exactly(layers).ends_only())
            .check();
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
async fn rejected_tool_calls_close_unread_typed_input_streams_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let agent = agent_key!(CALLER_AGENT_TYPE, "rejected-typed-input");
    let worker = fixture
        .executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;
    for missing_tool in [true, false] {
        let closed: bool = fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &agent,
                "reject_typed_input",
                data_value!(missing_tool),
            )
            .await?
            .into_typed()?;
        assert!(
            closed,
            "rejected input writer must observe consumer closure"
        );
    }
    let live = fixture
        .executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?;
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    assert_eq!(
        replay_probe(&fixture.executor, &fixture.caller, &agent).await?,
        "replayed"
    );
    let replayed = fixture
        .executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        &replayed[..live.len()],
        live.as_slice(),
        "rejected input replay changed its history"
    );
    let retained_end = live.last().expect("recorded rejections").oplog_index;
    assert!(
        replayed[live.len()..]
            .iter()
            .all(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.start_index > retained_end,
                PublicOplogEntry::Cancelled(cancel) => cancel.start_index > retained_end,
                _ => true,
            }),
        "replay appended a replacement terminal for a recorded call"
    );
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
    let mut fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::default(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let mut provider_checkpoints = PromiseCheckpointServer::start().await?;
    let mut caller_checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "session-failure-cancellation");
    let worker = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            provider_checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain(caller_checkpoints.agent_env("CALLER"))
                .collect(),
            Vec::new(),
        )
        .await?;
    let executor = &fixture.executor;
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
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
        wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &provider).await?;
        executor
            .complete_promise_at(&worker, caller.oplog_index)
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
            .stream_session_records()
            .expect("the stream session records decode")
            .into_iter()
            .filter_map(|(_, record)| match record {
                StreamSessionRecord::Finished(record) => Some(record.result),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let live = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        finished_sessions(&live),
        vec![Err(SessionFailure::Interrupted(
            InterruptKind::EntityCancellation
        ))]
    );
    assert!(
        live.iter().any(
            |entry| matches!(&entry.entry, PublicOplogEntry::Cancelled(cancel)
            if live
                .call(cancel.start_index)
                .start
                .is_some_and(|start| is_start_of(&start.entry, ENTITY_INVOKE_FN)))
        ),
        "the oplog records the Cancelled of an entity body"
    );

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let probe = replay_probe(&fixture.executor, &fixture.caller, &agent).await?;
    assert_eq!(probe, "replayed");
    let replayed = fixture
        .executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?;
    assert_kept_history(
        &live,
        &replayed,
        "recovery changed the recorded history of the cancelled invocation",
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
        TestExecutorOverrides::default().with_environment_state(&environment_state),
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
    let metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
                .bound_to(CALLER_AGENT_TYPE)
                .build(),
        ),
    );

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "attempt-identity-replay");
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

    let call = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "concurrent_attempt_identity_replay",
        data_value!(),
    );
    let crash_and_replay = async {
        within(
            SETTLE_TIMEOUT,
            "the first activation lookup to block",
            environment_state.wait_for_first_call_to_block(),
        )
        .await?;
        let original_provider = provider_checkpoints
            .reach("attempt-identity-accepted")
            .await?;
        original_provider
            .release()
            .map_err(|_| anyhow::anyhow!("original accepted tool checkpoint was dropped"))?;
        wait_for_active_tool_operations(&executor, &worker_id, 0).await?;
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
        .first_index_of(|entry| is_start_of(entry, ENTITY_INVOKE_FN))
        .expect("second attempt retained its accepted Start");
    let rejected_start = oplog
        .first_index_of(|entry| is_start_of(entry, INVOCATION_REJECTED_FN))
        .expect("first attempt retained its rejected Start");
    assert!(
        accepted_start < rejected_start,
        "the later accepted attempt must be durably ordered before the earlier rejected attempt"
    );
    assert!(
        executor
            .active_entity_metadata(&worker_id)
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
    let streaming = native_streaming_definition();
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            native_tool_metadata: Some(streaming.clone()),
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = SUSPEND_CHECK_INTERVAL;
            })),
            ..Default::default()
        },
    )
    .await?;
    let executor = &fixture.executor;
    let mut state = fixture.provider_deployment();
    let native = native_deployment_state(
        fixture.context.account_id,
        CALLER_AGENT_TYPE,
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
    fixture.deploy(state);
    let agent = agent_key!(CALLER_AGENT_TYPE, "native-veto-long-clock");
    let worker = executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;
    let gate = executor
        .invoke_and_await_agent(&fixture.caller, &agent, "native_veto_gate", data_value!())
        .await?
        .into_return_value()
        .expect("promise gate");
    let gate_promise_id = PromiseId::from_value(&gate).expect("promise gate id");
    let loads = executor.instance_load_count(&worker.agent_id);
    let effects = executor.native_test_effect_count();
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent,
        "native_veto_with_long_clock",
        crate::raw_params(vec![gate]),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("native gate finished early: {result:?}"),
        started = poll_until(
            NATIVE_EFFECT_TIMEOUT,
            NATIVE_EFFECT_POLL_INTERVAL,
            "the native tool to perform its effect",
            || async {
                let count = executor.native_test_effect_count();
                Ok(if count == effects {
                    Err(format!("native effects: {count}"))
                } else {
                    Ok(())
                })
            },
        ) => { started?; }
    }
    assert_executing_native_vetoes_unload(executor, &worker, &mut invocation, loads).await;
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
        unloaded = executor.wait_for_suspended_unload(&worker, UNLOAD_TIMEOUT) => { unloaded?; }
    }
    let result = within(
        NATIVE_TIMER_TIMEOUT,
        "the cancelled native invocation after its timer",
        invocation,
    )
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
            &fixture.caller,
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

/// Over [`VETO_WINDOW`], sampled every [`VETO_SAMPLE_INTERVAL`], the executing native tool keeps
/// its owner loaded, not reloaded and not suspended. Panics when `invocation` finishes first.
async fn assert_executing_native_vetoes_unload<F>(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    invocation: &mut F,
    loads: usize,
) where
    F: Future<Output = anyhow::Result<AgentResult>> + Unpin,
{
    tokio::select! {
        result = &mut *invocation => panic!("native gate finished early: {result:?}"),
        _ = async {
            let until = tokio::time::Instant::now() + VETO_WINDOW;
            while tokio::time::Instant::now() < until {
                tokio::time::sleep(VETO_SAMPLE_INTERVAL).await;
                assert!(executor.worker_is_loaded(worker).await, "executing native must veto unloading");
                assert_eq!(executor.instance_load_count(&worker.agent_id), loads);
                assert!(!executor.get_oplog(worker, OplogIndex::INITIAL).await.unwrap()
                    .iter().any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_))),
                    "executing native must veto automatic suspension");
            }
        } => {}
    }
}

/// An executor whose environment holds two caller components side by side, each with its own
/// agent config and its own config key scope for the native streaming tool.
struct NativeConfigCallers {
    executor: TestWorkerExecutor,
    /// Config `narrowed-*`; the binding may read only `allowed`.
    narrowed: ComponentDto,
    /// Config `empty-*`; the binding may read no key.
    empty: ComponentDto,
}

/// Starts an executor and stores both config callers in one environment, then binds the native
/// streaming tool to each with its own scope, before any agent runs. A test that reads through
/// one caller therefore also proves that the sibling's binding and config are not used.
async fn native_config_callers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
) -> anyhow::Result<NativeConfigCallers> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let streaming = native_streaming_definition();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        }
        .with_environment_state(&environment_state),
    )
    .await?;
    let store = async |name: &str, allowed: &str, denied: &str| {
        executor
            .component_dep(&context.default_environment_id, caller)
            .unique()
            .name(name)
            .with_agent_config(
                CALLER_AGENT_TYPE,
                vec![
                    AgentConfigEntryDto {
                        path: vec!["allowed".to_string()],
                        value: json!(allowed).into(),
                    },
                    AgentConfigEntryDto {
                        path: vec!["denied".to_string()],
                        value: json!(denied).into(),
                    },
                ],
            )
            .store()
            .await
    };
    let narrowed = store(
        "native-config-narrowed",
        "narrowed-allowed",
        "narrowed-denied",
    )
    .await?;
    let empty = store("native-config-empty", "empty-allowed", "empty-denied").await?;
    let owner = ToolBindingOwner::AgentType {
        agent_type_name: AgentTypeName(CALLER_AGENT_TYPE.to_string()),
    };
    for (component, scope) in [
        (
            &narrowed,
            ConfigKeyScope::Keys(BTreeSet::from([CanonicalAgentConfigPath(vec![
                "allowed".to_string(),
            ])])),
        ),
        (&empty, ConfigKeyScope::Keys(BTreeSet::new())),
    ] {
        let mut deployment = native_deployment_state(
            context.account_id,
            CALLER_AGENT_TYPE,
            streaming.clone(),
            native_test_tool_metadata(),
        );
        deployment
            .tool_bindings
            .get_mut(&owner)
            .unwrap()
            .get_mut(&ToolName::try_from("native-streaming").unwrap())
            .unwrap()
            .config_keys_readable = scope;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            component.id,
            component.revision,
            Some(deployment),
        );
    }
    Ok(NativeConfigCallers {
        executor,
        narrowed,
        empty,
    })
}

/// Invokes `native_config` for `key` on the agent `agent_name` of `component`.
async fn native_config(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_name: &str,
    key: &str,
) -> anyhow::Result<String> {
    executor
        .invoke_and_await_agent(
            component,
            &agent_key!(CALLER_AGENT_TYPE, agent_name),
            "native_config",
            data_value!(key),
        )
        .await?
        .into_typed::<String>()
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_tool_config_reads_only_the_narrowed_keys(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let NativeConfigCallers {
        executor, narrowed, ..
    } = native_config_callers(last_unique_id, deps, caller).await?;
    assert_eq!(
        native_config(&executor, &narrowed, "native-config-narrowed", "allowed").await?,
        "narrowed-allowed"
    );
    assert_eq!(
        native_config(&executor, &narrowed, "native-config-narrowed", "denied").await?,
        "denied"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn native_tool_config_with_an_empty_key_scope_reads_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let NativeConfigCallers {
        executor, empty, ..
    } = native_config_callers(last_unique_id, deps, caller).await?;
    for key in ["allowed", "denied"] {
        assert_eq!(
            native_config(&executor, &empty, "native-config-empty", key).await?,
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
    let streaming = native_streaming_definition();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        }
        .with_environment_state(&environment_state),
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
            CALLER_AGENT_TYPE,
            streaming.clone(),
            native_test_tool_metadata(),
        )),
    );

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "native-runtime");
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
            native_tool_metadata: Some(streaming.clone()),
            ..Default::default()
        }
        .with_environment_state(&isolated_environment_state),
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
            CALLER_AGENT_TYPE,
            streaming,
            native_test_tool_metadata(),
        )),
    );
    isolated_executor
        .invoke_and_await_agent(
            &isolated_caller_component,
            &agent_key!(CALLER_AGENT_TYPE, "isolated-native-runtime"),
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
    let _pressure = ATTACHMENT_PRESSURE_TEST_PERMIT.acquire().await.unwrap();
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let probe = Arc::new(NativeReplayUpgradeProbe::default());
    let streaming = native_streaming_definition();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            native_tool_metadata: Some(streaming.clone()),
            native_replay_upgrade_probe: Some(probe.clone()),
            configure: Some(Arc::new(|config| {
                config.limits.max_tool_attachment_bytes = 2 * NATIVE_OUTPUT_BYTES as usize;
                config.memory.system_memory_override = Some(ATTACHMENT_POOL_BYTES);
                config.memory.worker_memory_ratio = 1.0;
                config.memory.component_size_coefficient = 0.0;
                config.memory.acquire_retry_delay = ATTACHMENT_ACQUIRE_RETRY_DELAY;
            })),
            ..Default::default()
        }
        .with_environment_state(&environment_state),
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
            CALLER_AGENT_TYPE,
            streaming,
            native_test_tool_metadata(),
        )),
    );
    let agent = agent_key!(CALLER_AGENT_TYPE, "native-upgrade-rejection");
    let worker = executor.start_agent(&caller.id, agent.clone()).await?;
    let invocation = executor.invoke_and_await_agent(
        &caller,
        &agent,
        "native_replay_upgrade_rejection",
        data_value!(),
    );
    let recover = fill_memory_pool_during_replay(&executor, &worker, &memory, &probe);
    let (result, NativeUpgradeOriginal { start, writes }) = tokio::try_join!(invocation, recover)?;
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
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "the oplog records no error"
    );
    let ends = oplog
        .call(start)
        .ends
        .into_iter()
        .map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => (entry.oplog_index, end.response.as_ref().unwrap()),
            _ => unreachable!("CallRecord::ends holds only End entries"),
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
    let controls = |entries: &[OplogEntry]| {
        entries
            .iter()
            .enumerate()
            .filter_map(|(offset, entry)| match entry {
                OplogEntry::ToolAttachmentControl {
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
    let what = "the owner to stop while idle";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            Ok(if executor.stop_worker_if_idle(&worker).await? {
                Ok(())
            } else {
                Err("the owner is not idle".to_string())
            })
        }),
    )
    .await??;
    executor.resume(&worker, true).await?;
    let replay_probe = within(
        SETTLE_TIMEOUT,
        "the replay probe",
        replay_probe(&executor, &caller, &agent),
    )
    .await??;
    assert_eq!(replay_probe, "replayed");
    assert_eq!(probe.reconstructed_prefixes.load(Ordering::SeqCst), 2);
    assert_eq!(
        controls(&executor.stored_oplog(&worker.agent_id).await),
        original_controls
    );
    let replayed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        replayed.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "the replay records no error"
    );
    assert_eq!(replayed.call(start).ends.len(), 1);
    assert_eq!(
        replayed
            .starts_of(TOOL_OUTPUT_WRITE_FN)
            .into_iter()
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>(),
        writes
    );
    Ok(())
}

/// The native tool operation of the attachment-upgrade test as its original run recorded it.
struct NativeUpgradeOriginal {
    /// The `Start` of the native tool operation.
    start: OplogIndex,
    /// The `Start`s of its two accepted output writes.
    writes: Vec<OplogIndex>,
}

/// Once the native tool has buffered both outputs, checks the original run, crashes and resumes
/// the owner, and, while replay holds the upgrade, grows a second agent until each output fits
/// in the memory pool but both do not; then lets the replay go on.
async fn fill_memory_pool_during_replay(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    memory: &ComponentDto,
    probe: &NativeReplayUpgradeProbe,
) -> anyhow::Result<NativeUpgradeOriginal> {
    within(
        SETTLE_TIMEOUT,
        "the original native run to buffer its outputs",
        probe.original_ready.notified(),
    )
    .await?;
    let active = executor.active_entity_metadata(worker).await.unwrap();
    let operation = active.tool_operations.operations.first().unwrap();
    let start = operation.start_index.unwrap();
    for output in [
        operation.stdout.as_ref().unwrap(),
        operation.stderr.as_ref().unwrap(),
    ] {
        assert_eq!(output.buffered_bytes as u64, NATIVE_OUTPUT_BYTES);
        assert_eq!(output.delivered_bytes, 0);
        assert_eq!(output.capacity_bytes as u64, 2 * NATIVE_OUTPUT_BYTES);
        assert!(!output.terminal_selected);
    }
    let original = executor.committed_oplog(worker).await?;
    let writes = original
        .starts_of(TOOL_OUTPUT_WRITE_FN)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 2);
    assert!(original.call(start).ends.is_empty());
    for write in &writes {
        let response = original
            .call(*write)
            .ends
            .into_iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.response.as_ref(),
                _ => None,
            })
            .expect("accepted native write End");
        let response = HostResponseToolAttachmentWrite::from_value(response.value())?;
        assert!(matches!(
            response.outcome,
            ToolAttachmentWriteOutcome::Accepted
        ));
    }
    executor.simulated_crash(worker).await?;
    executor.resume(worker, true).await?;
    within(
        SETTLE_TIMEOUT,
        "the replay to reach the held upgrade",
        probe.replay_ready.notified(),
    )
    .await?;
    let owner_memory = executor.worker_memory_requirement(worker).await?;
    let pressure_agent = agent_key!("LargeDynamicMemoryAgent", "native-upgrade-pressure");
    let pressure_worker = executor
        .start_agent(&memory.id, pressure_agent.clone())
        .await?;
    let initial = executor.worker_memory_requirement(&pressure_worker).await?;
    let growth = ATTACHMENT_POOL_BYTES
        .checked_sub(owner_memory + initial + 12 * 1024 * 1024)
        .expect("pressure calibration headroom")
        / (1024 * 1024);
    assert!(growth > 0);
    executor
        .invoke_agent(
            memory,
            &pressure_agent,
            "run_with_memory_and_work",
            data_value!(growth, 120_000_u64),
        )
        .await?;
    let what = "the pressure agent to leave room for one output only";
    let pressure_memory = within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            let current = executor.worker_memory_requirement(&pressure_worker).await?;
            Ok(
                if current + owner_memory + 2 * NATIVE_OUTPUT_BYTES > ATTACHMENT_POOL_BYTES {
                    Ok(current)
                } else {
                    Err(format!("pressure agent memory {current}"))
                },
            )
        }),
    )
    .await??;
    assert!(
        pressure_memory + owner_memory + NATIVE_OUTPUT_BYTES <= ATTACHMENT_POOL_BYTES,
        "each output fits but both do not"
    );
    assert_eq!(
        executor.get_worker_metadata(&pressure_worker).await?.status,
        AgentStatus::Running
    );
    probe.release_replay.notify_one();
    Ok(NativeUpgradeOriginal { start, writes })
}

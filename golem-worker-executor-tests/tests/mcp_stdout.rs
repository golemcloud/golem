// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

use crate::Tracing;
use crate::tool_discovery::deployment_state;
use axum::extract::Path;
use axum::routing::{get, post};
use axum::{Json, Router};
use golem_common::model::agent::{AgentTypeName, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::mcp_import::{McpImport, McpImportSource};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::model::{IdempotencyKey, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_mcp_import::tool::{Limits, ProjectedTool};
use golem_mcp_import::transport::PROTOCOL_VERSION;
use golem_service_base::clients::registry::McpRuntimeCredential;
use golem_service_base::model::mcp_import::McpImportObservation;
use golem_test_framework::dsl::{AgentResult, SETTLE_TIMEOUT, TestDsl, spin_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start_with_overrides,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

const ATTACHMENT_BYTES: usize = 64 * 1024;
const NAMES: [&str; 9] = [
    "crash",
    "text",
    "binary",
    "mixed",
    "empty",
    "error",
    "cancel",
    "cancel-presence",
    "cancel-output",
];
const DEPLOYMENT_REVISION: u64 = 70;

const MCP_CALL: &str = "golem::tool::mcp::call";
const MCP_PRESENCE: &str = "golem::tool::mcp::presence";
const ENTITY_INVOKE: &str = "golem::entity::invoke";
const COLLECT_STDOUT: &str = "tool_rpc_collect_stdout";
const CANCEL_AND_COLLECT_STDOUT: &str = "tool_rpc_cancel_and_collect_stdout";

/// How long the completed replay may take before the test reports what it waits on.
const REPLAY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the diagnostics of a stalled replay wait for the active entity metadata.
const DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(5);

/// The checkpoint name the guest reached, and the sender that lets it continue.
type Arrival = (String, oneshot::Sender<()>);

/// The result of the tool call and the stdout bytes that the guest collected.
type CollectedStdout = (Result<(), String>, Result<Vec<u8>, String>);

/// The result of a cancelled tool call, the stdout bytes that the guest read before the stream
/// ended, and the stream failure, if any.
type CancelledStdout = (Result<(), String>, Vec<u8>, Option<String>);

fn projected_tool(name: &str) -> ProjectedTool {
    ProjectedTool::new(
        &json!({
            "name": name,
            "description": name,
            "inputSchema": {"type":"object", "properties":{}, "additionalProperties":false}
        }),
        name,
        Limits::default(),
    )
    .unwrap()
}

fn observation(source: McpImportSource, names: &[&str]) -> McpImportObservation {
    McpImportObservation {
        source,
        protocol_version: PROTOCOL_VERSION.to_string(),
        tools: names.iter().map(|name| projected_tool(name)).collect(),
        diagnostics: Vec::new(),
    }
}

/// Deploys the MCP server at `mcp_port` as the MCP import of `component`, with the tools in
/// [`NAMES`] and a credential for each.
fn install_mcp_import(
    service: &TestEnvironmentStateService,
    context: &TestContext,
    component: &ComponentDto,
    mcp_port: u16,
) {
    let mut deployment = deployment_state(
        &AgentTypeName("GolemHostApi".into()),
        DEPLOYMENT_REVISION,
        component.revision,
        &[],
    );
    deployment.mcp_imports.push(McpImport {
        url: format!("http://127.0.0.1:{mcp_port}/mcp"),
        auth: None,
        security_scheme: None,
        prefix: None,
        include: None,
        exclude: None,
        version: None,
        initial_card: None,
        issued_initial_card: None,
    });
    service.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(deployment),
    );
    let source = McpImportSource {
        environment_id: context.default_environment_id,
        deployment_revision: DEPLOYMENT_REVISION.try_into().unwrap(),
        import_index: 0,
        upstream_tool_name: String::new(),
    };
    service.set_mcp_observation(source.clone(), Ok(observation(source.clone(), &NAMES)));
    for name in NAMES {
        let mut credential_source = source.clone();
        credential_source.upstream_tool_name = name.into();
        service.set_mcp_credential(
            credential_source,
            McpRuntimeCredential {
                credential: None,
                oauth_grant_generation: None,
            },
        );
    }
}

/// The `GolemHostApi` agent that calls the MCP tools, with the test doubles it reaches.
struct McpStdoutAgent {
    service: Arc<TestEnvironmentStateService>,
    calls: Arc<Mutex<Vec<String>>>,
    arrived: UnboundedReceiver<Arrival>,
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

impl McpStdoutAgent {
    /// Starts `tool_rpc_collect_stdout` on the `crash` tool with the `before-read` checkpoint.
    fn spawn_collect_stdout(
        &self,
        executor: &TestWorkerExecutor,
        key: &IdempotencyKey,
    ) -> JoinHandle<anyhow::Result<AgentResult>> {
        executor.spawn_invoke_and_await_with_key(
            &self.component,
            &self.agent_id,
            key,
            COLLECT_STDOUT,
            data_value!("crash", Some("before-read".to_string())),
        )
    }

    async fn oplog(
        &self,
        executor: &TestWorkerExecutor,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await
    }
}

/// Crashes the executor after the MCP response was committed but before the guest read its
/// stdout; the recovery replays the response without resending `tools/call`. Returns the new
/// executor.
async fn crash_before_stdout_read_recovers(
    mut executor: TestWorkerExecutor,
    agent: &mut McpStdoutAgent,
    checkpoint_server: &mut AbortOnDropHandle<()>,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    overrides: &TestExecutorOverrides,
    expected_large: &[u8],
) -> anyhow::Result<TestWorkerExecutor> {
    let key = IdempotencyKey::fresh();
    let waiter = agent.spawn_collect_stdout(&executor, &key);
    let (checkpoint, release) = tokio::select! {
        biased;
        result = &mut *checkpoint_server => {
            panic!("checkpoint server terminated before first checkpoint: {result:?}")
        }
        arrived = within(SETTLE_TIMEOUT, "the first checkpoint", agent.arrived.recv()) => {
            match arrived? {
                Some(arrived) => arrived,
                None => {
                    let result = (&mut *checkpoint_server).await;
                    panic!("checkpoint server stopped before first checkpoint: {result:?}")
                }
            }
        }
    };
    assert_eq!(checkpoint, "before-read");
    {
        let executor = &executor;
        let worker_id = &agent.worker_id;
        spin_until(
            SETTLE_TIMEOUT,
            "the MCP response to be committed before stdout consumption",
            || async move {
                let oplog = executor
                    .get_oplog(worker_id, OplogIndex::INITIAL)
                    .await
                    .unwrap();
                let start = oplog
                    .starts_of(MCP_CALL)
                    .first()
                    .map(|entry| entry.oplog_index);
                if start.is_some_and(|start| !oplog.call(start).ends.is_empty()) {
                    let entity = *oplog
                        .starts_of(ENTITY_INVOKE)
                        .first()
                        .expect("outer entity Start");
                    assert!(
                        oplog.call(entity.oplog_index).ends.is_empty(),
                        "crash must precede entity completion while stdout is backpressured"
                    );
                    if let Some(stdout) = executor
                        .active_entity_metadata(worker_id)
                        .await
                        .and_then(|active| active.tool_operations.operations.into_iter().next())
                        .and_then(|operation| operation.stdout)
                        && stdout.buffered_bytes == ATTACHMENT_BYTES
                    {
                        assert_eq!(stdout.delivered_bytes, 0);
                        assert!(!stdout.terminal_selected);
                        return Ok(Ok(()));
                    }
                }
                Ok(Err(
                    "the MCP response is not committed with a full stdout buffer".to_string(),
                ))
            },
        )
        .await?;
    }
    assert_eq!(agent.calls.lock().unwrap().as_slice(), ["crash"]);
    waiter.abort();
    let _ = waiter.await;
    drop(executor);
    drop(release);

    executor = start_with_overrides(deps, context, overrides.clone()).await?;
    let recovery = agent.spawn_collect_stdout(&executor, &key);
    let (checkpoint, release) = within(
        SETTLE_TIMEOUT,
        "the replayed checkpoint",
        agent.arrived.recv(),
    )
    .await?
    .expect("replayed checkpoint server stopped");
    assert_eq!(checkpoint, "before-read");
    release.send(()).expect("replayed checkpoint disconnected");
    let recovered = recovery.await??.into_typed::<CollectedStdout>()?;
    assert_eq!(recovered.0, Ok(()));
    assert_eq!(recovered.1.map_err(anyhow::Error::msg)?, expected_large);
    assert_eq!(
        agent.calls.lock().unwrap().as_slice(),
        ["crash"],
        "replay resent tools/call"
    );
    Ok(executor)
}

/// A tool whose result the guest collects as stdout.
struct StdoutCase {
    name: &'static str,
    expected: Vec<u8>,
    succeeds: bool,
}

/// Only streamable content becomes stdout: text and binary content does, mixed content and an
/// error result give empty stdout.
async fn projects_only_streamable_content(
    executor: &TestWorkerExecutor,
    agent: &McpStdoutAgent,
) -> anyhow::Result<()> {
    for StdoutCase {
        name,
        expected,
        succeeds,
    } in [
        StdoutCase {
            name: "text",
            expected: b"hello stdout".to_vec(),
            succeeds: true,
        },
        StdoutCase {
            name: "binary",
            expected: vec![0, 255, 1],
            succeeds: true,
        },
        StdoutCase {
            name: "mixed",
            expected: Vec::new(),
            succeeds: true,
        },
        StdoutCase {
            name: "empty",
            expected: Vec::new(),
            succeeds: true,
        },
        StdoutCase {
            name: "error",
            expected: Vec::new(),
            succeeds: false,
        },
    ] {
        let outcome = executor
            .invoke_and_await_typed::<CollectedStdout>(
                &agent.component,
                &agent.agent_id,
                COLLECT_STDOUT,
                data_value!(name, Option::<String>::None),
            )
            .await?;
        assert_eq!(
            outcome.0.is_ok(),
            succeeds,
            "{name} result: {:?}",
            outcome.0
        );
        assert_eq!(
            outcome.1.map_err(anyhow::Error::msg)?,
            expected,
            "{name} stdout"
        );
    }
    let oplog = agent.oplog(executor).await?;
    six_mcp_calls_with_six_ends(&oplog).check();
    Ok(())
}

/// Six `MCP_CALL` calls, with six `End` entries between them.
fn six_mcp_calls_with_six_ends(oplog: &[PublicOplogEntryWithIndex]) -> OplogRules<'_> {
    OplogRules::of(oplog)
        .count(format!("{MCP_CALL} Start"), Count::exactly(6), |entry| {
            matches!(entry, PublicOplogEntry::Start(start) if start.function_name == MCP_CALL)
        })
        .calls(Calls::named(MCP_CALL))
        .total(Terminals::exactly(6).ends_only())
}

/// Cancels the MCP invocation of tool `name` while it is held at its checkpoint. A body that
/// is still running settles its result and stdout with the ordinary cancellation: a pending MCP
/// call or presence read is cancelled, and an accepted MCP response and its accepted stdout bytes
/// survive. A body that already returned (`text`) keeps its selected result and output.
async fn cancel_at_checkpoint(
    executor: &TestWorkerExecutor,
    agent: &mut McpStdoutAgent,
    name: &'static str,
    expected_large: &[u8],
) -> anyhow::Result<()> {
    let cancelled = executor.spawn_invoke_and_await(
        &agent.component,
        &agent.agent_id,
        CANCEL_AND_COLLECT_STDOUT,
        data_value!(name),
    );
    let (checkpoint, release) = within(
        SETTLE_TIMEOUT,
        "the cancellation checkpoint",
        agent.arrived.recv(),
    )
    .await?
    .expect("cancellation checkpoint server stopped");
    assert_eq!(checkpoint, name);
    {
        let service = &agent.service;
        let calls = &agent.calls;
        let worker_id = &agent.worker_id;
        spin_until(
            SETTLE_TIMEOUT,
            "the MCP invocation to reach its cancellation checkpoint",
            || async move {
                let ready = match name {
                    "cancel-presence" => service.mcp_observation_refreshes().contains(&true),
                    "text" => {
                        executor.commit_oplog(&worker_id.agent_id).await.unwrap();
                        let oplog = executor
                            .get_oplog(worker_id, OplogIndex::INITIAL)
                            .await
                            .unwrap();
                        let body = oplog.starts_of(ENTITY_INVOKE).last().map(|e| e.oplog_index);
                        calls
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|called| called.as_str() == name)
                            .count()
                            == 2
                            && body.is_some_and(|body| !oplog.call(body).ends.is_empty())
                    }
                    "cancel-output" => {
                        let oplog = executor
                            .get_oplog(worker_id, OplogIndex::INITIAL)
                            .await
                            .unwrap();
                        let start = oplog.starts_of(MCP_CALL).last().map(|e| e.oplog_index);
                        let called = calls.lock().unwrap().iter().any(|called| called == name);
                        called
                            && start.is_some_and(|start| !oplog.call(start).ends.is_empty())
                            && executor
                                .active_entity_metadata(worker_id)
                                .await
                                .and_then(|active| {
                                    active.tool_operations.operations.into_iter().next()
                                })
                                .and_then(|operation| operation.stdout)
                                .is_some_and(|stdout| {
                                    stdout.buffered_bytes == ATTACHMENT_BYTES
                                        && stdout.delivered_bytes == 0
                                        && !stdout.terminal_selected
                                })
                    }
                    _ => calls.lock().unwrap().iter().any(|called| called == name),
                };
                Ok(if ready {
                    Ok(())
                } else {
                    Err(format!("{name} has not reached its checkpoint"))
                })
            },
        )
        .await?;
    }
    release
        .send(())
        .expect("cancellation checkpoint disconnected");
    let (checkpoint, release) = within(
        SETTLE_TIMEOUT,
        "the checkpoint before the stdout read",
        agent.arrived.recv(),
    )
    .await?
    .expect("cancellation checkpoint server stopped");
    assert_eq!(checkpoint, name);
    {
        let worker_id = &agent.worker_id;
        spin_until(
            SETTLE_TIMEOUT,
            "the MCP body to end before its stdout is read",
            || async move {
                executor.commit_oplog(&worker_id.agent_id).await?;
                let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
                let ended = oplog
                    .starts_of(ENTITY_INVOKE)
                    .last()
                    .is_some_and(|body| !oplog.call(body.oplog_index).ends.is_empty());
                Ok(if ended {
                    Ok(())
                } else {
                    Err(format!("the body of {name} has not ended"))
                })
            },
        )
        .await?;
    }
    release
        .send(())
        .expect("stdout read checkpoint disconnected");
    let cancelled = cancelled.await??.into_typed::<CancelledStdout>()?;
    if name == "text" {
        assert_eq!(
            cancelled,
            (Ok(()), b"hello stdout".to_vec(), None),
            "cancellation after the body returned must preserve its selected result and output"
        );
        return Ok(());
    }
    assert!(
        cancelled
            .0
            .as_ref()
            .is_err_and(|error| error.contains("Cancelled")),
        "{name}: ordinary ToolRpc cancellation must settle the result: {:?}",
        cancelled.0
    );
    assert_eq!(
        cancelled.2,
        Some("ByteStreamFailure::Cancelled".to_string()),
        "cancelled stdout must settle with the ordinary attachment cancellation"
    );
    if name == "cancel-output" {
        assert_eq!(
            cancelled.1,
            expected_large[..ATTACHMENT_BYTES],
            "accepted stdout bytes survive cancellation before reader release"
        );
    } else {
        assert!(cancelled.1.is_empty());
    }
    let oplog = agent.oplog(executor).await?;
    let cancel_start = *oplog
        .starts_of(MCP_CALL)
        .last()
        .expect("cancelled MCP Start");
    if name == "cancel" {
        assert!(
            !oplog
                .call(cancel_start.oplog_index)
                .cancellations
                .is_empty(),
            "the pending MCP call must be cancelled durably"
        );
    } else {
        assert!(
            !oplog.call(cancel_start.oplog_index).ends.is_empty(),
            "the accepted MCP response must survive cancellation"
        );
    }
    if name == "cancel-presence" {
        let presence = *oplog
            .starts_of(MCP_PRESENCE)
            .last()
            .expect("presence Start");
        assert!(
            !oplog.call(presence.oplog_index).cancellations.is_empty(),
            "the pending presence read must be cancelled durably"
        );
    }
    Ok(())
}

/// Restarts the executor without MCP observations and credentials: the replay of the completed
/// cancellations repeats no upstream call, credential request or metadata refresh.
async fn replay_completed_cancellations(
    executor: TestWorkerExecutor,
    agent: &mut McpStdoutAgent,
) -> anyhow::Result<()> {
    let service = &agent.service;
    let call_count = agent.calls.lock().unwrap().len();
    let credential_request_count = service.mcp_credential_requests().len();
    let observation_request_count = service.mcp_observation_requests().len();
    let refresh_count = service.mcp_observation_refreshes().len();
    service.clear_mcp_observations();
    service.clear_mcp_credentials();
    tracing::info!(agent_id = %agent.worker_id, "Starting executor for completed MCP replay");
    let executor = within(
        SETTLE_TIMEOUT,
        "the executor startup before completed MCP replay",
        executor.restart(Teardown::Drop),
    )
    .await??;
    tracing::info!(agent_id = %agent.worker_id, "Replaying completed MCP history");
    let replayed = within(
        REPLAY_TIMEOUT,
        "the completed MCP replay",
        executor.invoke_and_await_agent(
            &agent.component,
            &agent.agent_id,
            "get_self_metadata_result",
            data_value!(),
        ),
    )
    .await;
    let replayed = match replayed {
        Ok(result) => result?.into_typed::<Result<String, String>>()?,
        Err(_) => {
            let active = within(
                DIAGNOSTICS_TIMEOUT,
                "the active entity metadata",
                executor.active_entity_metadata(&agent.worker_id),
            )
            .await;
            let checkpoint = agent.arrived.try_recv().map(|(name, _)| name);
            let replay_calls = agent.calls.lock().unwrap().clone();
            let credentials = service.mcp_credential_requests().len();
            let observations = service.mcp_observation_requests().len();
            panic!(
                "completed MCP replay stalled; active entity: {active:?}; \
                 upstream calls: {replay_calls:?} (expected {call_count}); \
                 credential requests: {credentials} (expected {credential_request_count}); \
                 observation requests: {observations} (expected {observation_request_count}); \
                 metadata refreshes after restart: {:?}; unexpected checkpoint: {checkpoint:?}",
                &service.mcp_observation_refreshes()[refresh_count..],
            );
        }
    };
    assert_eq!(replayed, Ok(agent.worker_id.agent_id.to_string()));
    assert_eq!(
        agent.calls.lock().unwrap().len(),
        call_count,
        "completed cancellation replay repeated upstream HTTP"
    );
    assert_eq!(
        service.mcp_credential_requests().len(),
        credential_request_count,
        "completed cancellation replay reacquired OAuth credentials"
    );
    assert_eq!(
        service.mcp_observation_requests().len(),
        observation_request_count,
        "completed presence cancellation replay refreshed metadata"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn mcp_stdout_is_durable_before_consumption_and_projects_only_streamable_content(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let large = (0..65_537).map(|i| format!("{i:06}\n")).collect::<String>();
    let expected_large = large.as_bytes().to_vec();
    let mcp_handler = post({
        let calls = calls.clone();
        move |Json(body): Json<Value>| {
            let calls = calls.clone();
            let large = large.clone();
            async move {
                let name = body["params"]["name"].as_str().unwrap().to_string();
                calls.lock().unwrap().push(name.clone());
                if name == "cancel" {
                    std::future::pending::<()>().await;
                }
                if name == "cancel-presence" {
                    return Json(json!({"jsonrpc":"2.0", "id":body["id"],
                        "error":{"code":-32602,"message":"invalid parameters"}}));
                }
                let result = match name.as_str() {
                    "crash" | "cancel-output" => json!({"content":[{"type":"text","text":large}]}),
                    "text" => json!({"content":[{"type":"text","text":"hello stdout"}]}),
                    "binary" => {
                        json!({"content":[{"type":"image","data":"AP8B","mimeType":"application/octet-stream"}]})
                    }
                    "mixed" => {
                        json!({"content":[{"type":"text","text":"not bytes"},{"type":"image","data":"AA==","mimeType":"application/octet-stream"}]})
                    }
                    "empty" => json!({"content":[{"type":"text","text":""}]}),
                    "error" => {
                        json!({"isError":true,"content":[{"type":"text","text":"upstream failed"}]})
                    }
                    "cancel" => unreachable!(),
                    _ => unreachable!(),
                };
                Json(json!({"jsonrpc":"2.0", "id":body["id"], "result":result}))
            }
        }
    });
    let mcp_server = LocalHttpServer::serve(Router::new().route("/mcp", mcp_handler)).await?;
    let mcp_port = mcp_server.port();

    let checkpoint_listener = TcpListener::bind("127.0.0.1:0").await?;
    let checkpoint_port = checkpoint_listener.local_addr()?.port();
    let (arrived_tx, arrived_rx) = unbounded_channel::<Arrival>();
    let checkpoint_handler = get(move |Path(name): Path<String>| {
        let arrived_tx = arrived_tx.clone();
        async move {
            let (release, wait) = oneshot::channel();
            arrived_tx.send((name, release)).unwrap();
            let _ = wait.await;
            "ok"
        }
    });
    let mut checkpoint_server = AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(
            checkpoint_listener,
            Router::new().route("/checkpoint/{name}", checkpoint_handler),
        )
        .await
        .unwrap();
    }));

    let context = TestContext::new(last_unique_id);
    let service = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(service.clone()),
        configure: Some(Arc::new(|config| {
            config.limits.max_tool_attachment_bytes = ATTACHMENT_BYTES;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    install_mcp_import(&service, &context, &component, mcp_port);
    let agent_id = agent_key!("GolemHostApi", "mcp-stdout");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([(
                "MCP_STDOUT_CHECKPOINT_PORT".to_string(),
                checkpoint_port.to_string(),
            )]),
            Vec::new(),
        )
        .await?;
    let mut agent = McpStdoutAgent {
        service,
        calls,
        arrived: arrived_rx,
        component,
        agent_id,
        worker_id,
    };

    let executor = crash_before_stdout_read_recovers(
        executor,
        &mut agent,
        &mut checkpoint_server,
        deps,
        &context,
        &overrides,
        &expected_large,
    )
    .await?;

    projects_only_streamable_content(&executor, &agent).await?;

    agent.service.set_mcp_refresh_gate(Arc::new(Notify::new()));
    for name in ["cancel", "cancel-presence", "cancel-output", "text"] {
        cancel_at_checkpoint(&executor, &mut agent, name, &expected_large).await?;
    }

    replay_completed_cancellations(executor, &mut agent).await?;
    drop(mcp_server);
    drop(checkpoint_server);
    Ok(())
}

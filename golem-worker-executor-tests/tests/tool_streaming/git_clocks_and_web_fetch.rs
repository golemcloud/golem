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

//! The built-in git tool, tool-entity clocks and built-in web-fetch.

use super::*;
use test_r::{test, timeout};

async fn invoke_git_tool_success(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    command: &str,
    fields: BTreeMap<&str, SchemaValue>,
) -> anyhow::Result<Option<SchemaValue>> {
    invoke_git_tool_success_with_key(
        executor,
        worker_id,
        fingerprint,
        IdempotencyKey::fresh(),
        caller,
        definition,
        command,
        fields,
    )
    .await
}

async fn invoke_git_tool_success_with_key(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    idempotency_key: IdempotencyKey,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    command: &str,
    mut fields: BTreeMap<&str, SchemaValue>,
) -> anyhow::Result<Option<SchemaValue>> {
    fields
        .entry("authentication")
        .or_insert(SchemaValue::Option { inner: None });
    if command == "config" {
        for key in ["add", "get-all", "unset", "unset-all"] {
            fields.entry(key).or_insert(SchemaValue::Bool(false));
        }
    }
    let command_path = vec![command.to_string()];
    let command_index = definition
        .command_index_by_path(&command_path)
        .ok_or_else(|| anyhow::anyhow!("git command '{command}' does not exist"))?;
    let model = definition.canonical_input_model(command_index)?;
    let schema = model.record_schema.clone();
    let values = model
        .fields
        .iter()
        .map(|field| {
            fields
                .get(field.name.as_str())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing canonical git field '{}'", field.name))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    invoke_git_tool_input(
        executor,
        worker_id,
        fingerprint,
        idempotency_key,
        caller,
        command_path,
        TypedSchemaValue::new(schema, SchemaValue::Record { fields: values }),
    )
    .await
}

/// Runs git from a command line, parsed the way the CLI and the bash tool parse it.
async fn invoke_git_tool_argv_success(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    args: &[&str],
) -> anyhow::Result<Option<SchemaValue>> {
    let command_line = args.join(" ");
    let argv = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
    let parsed = argv::parse(definition, &argv)
        .map_err(|error| anyhow::anyhow!("git {command_line} was rejected: {error}"))?;
    let ParsedToolArguments::Invoke {
        command_path,
        input,
    } = parsed
    else {
        anyhow::bail!("git {command_line} printed help instead of running");
    };
    invoke_git_tool_input(
        executor,
        worker_id,
        fingerprint,
        IdempotencyKey::fresh(),
        caller,
        command_path,
        *input,
    )
    .await
}

async fn invoke_git_tool_input(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    idempotency_key: IdempotencyKey,
    caller: golem_common::model::caller::Caller,
    command_path: Vec<String>,
    input: TypedSchemaValue,
) -> anyhow::Result<Option<SchemaValue>> {
    let command = command_path.join(" ");
    let output = executor
        .invoke_external_tool(
            worker_id,
            fingerprint,
            idempotency_key,
            ToolName::try_from("git").unwrap(),
            command_path,
            input,
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result } = output.result else {
        anyhow::bail!("expected git tool result, got {output:?}");
    };
    match result {
        Ok(result) => Ok(result.result.map(|value| value.into_parts().1)),
        Err(error) => anyhow::bail!("git {command} failed: {error:?}"),
    }
}

fn optional_string(value: Option<&str>) -> SchemaValue {
    SchemaValue::Option {
        inner: value.map(|value| Box::new(SchemaValue::String(value.to_string()))),
    }
}

fn string_list(values: &[&str]) -> SchemaValue {
    SchemaValue::List {
        elements: values
            .iter()
            .map(|value| SchemaValue::String((*value).to_string()))
            .collect(),
    }
}

fn optional_u64(value: Option<u64>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::u64()),
        SchemaValue::Option {
            inner: value.map(|value| Box::new(SchemaValue::U64(value))),
        },
    )
}

fn optional_bool(value: Option<bool>) -> (SchemaType, SchemaValue) {
    (
        SchemaType::option(SchemaType::bool()),
        SchemaValue::Option {
            inner: value.map(|value| Box::new(SchemaValue::Bool(value))),
        },
    )
}

fn web_fetch_input(
    url: String,
    timeout_ms: Option<u64>,
    max_response_bytes: Option<u64>,
    max_redirects: Option<u32>,
    convert_html_to_text: Option<bool>,
) -> TypedSchemaValue {
    let timeout_ms = optional_u64(timeout_ms);
    let max_response_bytes = optional_u64(max_response_bytes);
    let max_redirects = optional_u32(max_redirects);
    let convert_html_to_text = optional_bool(convert_html_to_text);
    filesystem_tool_input(vec![
        ("url", SchemaType::string(), SchemaValue::String(url)),
        ("timeout-ms", timeout_ms.0, timeout_ms.1),
        (
            "max-response-bytes",
            max_response_bytes.0,
            max_response_bytes.1,
        ),
        ("max-redirects", max_redirects.0, max_redirects.1),
        (
            "convert-html-to-text",
            convert_html_to_text.0,
            convert_html_to_text.1,
        ),
    ])
}

async fn invoke_web_fetch(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    definition: &golem_common::schema::tool::Tool,
    idempotency_key: IdempotencyKey,
    input: TypedSchemaValue,
) -> anyhow::Result<
    Result<
        Option<SchemaValue>,
        golem_common::model::oplog::payload::types::SerializableToolRpcError,
    >,
> {
    let command_index = definition
        .command_index_by_path(&[])
        .expect("web-fetch root command exists");
    let input_schema = definition.canonical_input_record_schema(command_index)?;
    let (_, input_value) = input.into_parts();
    let output = executor
        .invoke_external_tool(
            worker_id,
            fingerprint,
            idempotency_key,
            ToolName::try_from("web-fetch").unwrap(),
            Vec::new(),
            TypedSchemaValue::new(input_schema, input_value),
            InvocationContextStack::fresh(),
            caller,
            None,
        )
        .await?;
    let AgentInvocationResult::ExternalTool { result } = output.result else {
        anyhow::bail!("expected web-fetch external tool result, got {output:?}");
    };
    Ok(result.map(|result| result.result.map(|value| value.into_parts().1)))
}

fn expect_web_fetch_success(
    result: Result<Option<SchemaValue>, SerializableToolRpcError>,
) -> anyhow::Result<(String, u16, Option<String>, String, bool)> {
    let Ok(Some(SchemaValue::Record { fields })) = result else {
        anyhow::bail!("expected successful web-fetch record, got {result:?}");
    };
    let [
        SchemaValue::String(final_url),
        SchemaValue::U16(status),
        SchemaValue::Option {
            inner: content_type,
        },
        SchemaValue::String(content),
        SchemaValue::Bool(truncated),
    ] = fields.as_slice()
    else {
        anyhow::bail!("unexpected web-fetch result fields: {fields:?}");
    };
    let content_type = match content_type {
        Some(value) => match value.as_ref() {
            SchemaValue::String(value) => Some(value.clone()),
            other => anyhow::bail!("unexpected web-fetch content type: {other:?}"),
        },
        None => None,
    };
    Ok((
        final_url.clone(),
        *status,
        content_type,
        content.clone(),
        *truncated,
    ))
}

struct WebFetchHttpServers {
    source_port: u16,
    target_port: u16,
    source_server: tokio::task::JoinHandle<()>,
    source_requests: Arc<AtomicUsize>,
    target_requests: Arc<AtomicUsize>,
    target_server: tokio::task::JoinHandle<()>,
    bounded_body_gate: Arc<tokio::sync::Notify>,
    timeout_started: tokio::sync::oneshot::Receiver<()>,
    timeout_cancelled: tokio::sync::oneshot::Receiver<()>,
    interrupted_started: tokio::sync::oneshot::Receiver<()>,
    interrupted_requests: Arc<AtomicUsize>,
}

async fn start_web_fetch_http_servers() -> WebFetchHttpServers {
    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    let target_requests = Arc::new(AtomicUsize::new(0));
    let target_requests_for_route = target_requests.clone();
    let target_server = tokio::spawn(async move {
        let app = Router::new().route(
            "/cross-host-final",
            get(move || async move {
                target_requests_for_route.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .header("content-type", "text/plain; charset=utf-8")
                    .body(Body::from("cross-host target"))
                    .unwrap()
            }),
        );
        axum::serve(target_listener, app).await.unwrap();
    });

    let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source_port = source_listener.local_addr().unwrap().port();
    let cross_host_location = format!("http://127.0.0.1:{target_port}/cross-host-final");
    let source_requests = Arc::new(AtomicUsize::new(0));
    let source_requests_for_routes = source_requests.clone();
    let bounded_body_gate = Arc::new(tokio::sync::Notify::new());
    let bounded_body_gate_for_route = bounded_body_gate.clone();
    let (timeout_started_tx, timeout_started) = tokio::sync::oneshot::channel();
    let timeout_started_tx = Arc::new(tokio::sync::Mutex::new(Some(timeout_started_tx)));
    let (timeout_cancelled_tx, timeout_cancelled) = tokio::sync::oneshot::channel();
    let timeout_cancelled_tx = Arc::new(tokio::sync::Mutex::new(Some(timeout_cancelled_tx)));
    let (interrupted_started_tx, interrupted_started) = tokio::sync::oneshot::channel();
    let interrupted_started_tx = Arc::new(tokio::sync::Mutex::new(Some(interrupted_started_tx)));
    let interrupted_requests = Arc::new(AtomicUsize::new(0));
    let interrupted_requests_for_route = interrupted_requests.clone();
    let source_server = tokio::spawn(async move {
        let app = Router::new()
            .route(
                "/html",
                get(|| async {
                    Response::builder()
                        .header("content-type", "text/html; charset=utf-8")
                        .body(Body::from(
                            "<html><body><h1>Fetch title</h1><script>hidden()</script><p>Readable body.</p></body></html>",
                        ))
                        .unwrap()
                }),
            )
            .route(
                "/missing",
                get(|| async {
                    Response::builder()
                        .status(axum::http::StatusCode::NOT_FOUND)
                        .header("content-type", "text/plain")
                        .body(Body::from("missing body"))
                        .unwrap()
                }),
            )
            .route(
                "/relative",
                get(|| async {
                    Response::builder()
                        .status(axum::http::StatusCode::FOUND)
                        .header("location", "/relative-final")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/relative-final",
                get(|| async {
                    Response::builder()
                        .header("content-type", "text/plain")
                        .body(Body::from("relative target"))
                        .unwrap()
                }),
            )
            .route(
                "/cross-host",
                get(move || {
                    let location = cross_host_location.clone();
                    async move {
                        Response::builder()
                            .status(axum::http::StatusCode::TEMPORARY_REDIRECT)
                            .header("location", location)
                            .body(Body::empty())
                            .unwrap()
                    }
                }),
            )
            .route(
                "/streaming",
                get(move || {
                    let gate = bounded_body_gate_for_route.clone();
                    async move {
                        let (body_tx, body_rx) = tokio::sync::mpsc::channel(3);
                        tokio::spawn(async move {
                            body_tx
                                .send(Ok::<_, Infallible>(Bytes::from_static(b"abc")))
                                .await
                                .ok();
                            // Reaching the configured limit must stop the fetch even if the peer
                            // keeps the response stream open without sending another byte.
                            body_tx
                                .send(Ok(Bytes::from_static(b"de")))
                                .await
                                .ok();
                            gate.notified().await;
                            body_tx
                                .send(Ok(Bytes::from_static(b"ghi")))
                                .await
                                .ok();
                        });
                        Response::builder()
                            .header("content-type", "text/plain")
                            .body(Body::from_stream(ReceiverStream::new(body_rx)))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/slow-stream",
                get(move || {
                    let started = timeout_started_tx.clone();
                    let cancelled = timeout_cancelled_tx.clone();
                    async move {
                        let (body_tx, body_rx) = tokio::sync::mpsc::channel(1);
                        tokio::spawn(async move {
                            if body_tx
                                .send(Ok::<_, Infallible>(Bytes::from_static(b"started")))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            if let Some(started) = started.lock().await.take() {
                                started.send(()).ok();
                            }
                            body_tx.closed().await;
                            if let Some(cancelled) = cancelled.lock().await.take() {
                                cancelled.send(()).ok();
                            }
                        });
                        Response::builder()
                            .header("content-type", "text/plain")
                            .body(Body::from_stream(ReceiverStream::new(body_rx)))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/slow-headers",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    Response::builder()
                        .header("content-type", "text/plain")
                        .body(Body::from("too late"))
                        .unwrap()
                }),
            )
            .route(
                "/interrupted",
                get(move || {
                    let attempt = interrupted_requests_for_route.fetch_add(1, Ordering::SeqCst);
                    let started = interrupted_started_tx.clone();
                    async move {
                        if attempt > 0 {
                            return Response::builder()
                                .header("content-type", "text/plain")
                                .body(Body::from("retried after interruption"))
                                .unwrap();
                        }

                        let (body_tx, body_rx) = tokio::sync::mpsc::channel(1);
                        tokio::spawn(async move {
                            if body_tx
                                .send(Ok::<_, Infallible>(Bytes::from_static(b"started")))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            if let Some(started) = started.lock().await.take() {
                                started.send(()).ok();
                            }
                            body_tx.closed().await;
                        });
                        Response::builder()
                            .header("content-type", "text/plain")
                            .body(Body::from_stream(ReceiverStream::new(body_rx)))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/invalid-utf8",
                get(|| async {
                    Response::builder()
                        .header("content-type", "text/plain; charset=utf-8")
                        .body(Body::from(Bytes::from_static(&[0xff])))
                        .unwrap()
                }),
            )
            .route(
                "/binary",
                get(|| async {
                    Response::builder()
                        .header("content-type", "application/octet-stream")
                        .body(Body::from(Bytes::from_static(&[0, 1, 2, 3])))
                        .unwrap()
                }),
            )
            .route(
                "/cycle",
                get(|| async {
                    Response::builder()
                        .status(axum::http::StatusCode::MOVED_PERMANENTLY)
                        .header("location", "/cycle#again")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .layer(axum::middleware::from_fn(
                move |request: Request, next: axum::middleware::Next| {
                let requests = source_requests_for_routes.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    next.run(request).await
                }
                },
            ));
        axum::serve(source_listener, app).await.unwrap();
    });

    WebFetchHttpServers {
        source_port,
        target_port,
        source_server,
        source_requests,
        target_requests,
        target_server,
        bounded_body_gate,
        timeout_started,
        timeout_cancelled,
        interrupted_started,
        interrupted_requests,
    }
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_tool_persists_local_workflow_across_invocations_and_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = || TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let filesystem_component = executor
        .component_dep(&context.default_environment_id, filesystem_tools)
        .store()
        .await?;
    let git_component = executor
        .component_dep(&context.default_environment_id, git_tool)
        .store()
        .await?;
    let filesystem_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", filesystem_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_definition = git_metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("git"))
        .expect("git component exports the git tool")
        .clone();
    let filesystem_definitions = filesystem_metadata
        .tools
        .iter()
        .map(|definition| {
            (
                ToolName::try_from(definition.name().unwrap()).unwrap(),
                definition.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();

    let mut deployment = ToolDeployment::new(context.account_id, &git_component)
        .tools(git_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    let filesystem_deployment = ToolDeployment::new(context.account_id, &filesystem_component)
        .tools(filesystem_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    deployment
        .registered_tools
        .extend(filesystem_deployment.registered_tools);
    for (owner, bindings) in filesystem_deployment.tool_bindings {
        deployment
            .tool_bindings
            .entry(owner)
            .or_default()
            .extend(bindings);
    }
    for bindings in deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "git-tool-lifecycle");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    let cwd = string_list(&["/workspace/repo"]);

    // Optional arguments reach git from a command line both when given and when left out.
    invoke_git_tool_argv_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        &["init", "-b", "main", "workspace/repo"],
    )
    .await?;
    for (key, value) in [
        ("user.name", "Integration Test"),
        ("user.email", "integration@example.com"),
    ] {
        invoke_git_tool_success(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &git_definition,
            "config",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("key", SchemaValue::String(key.to_string())),
                ("value", optional_string(Some(value))),
                ("local", SchemaValue::Bool(true)),
            ]),
        )
        .await?;
    }
    invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/hello.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("hello\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "add",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&["hello.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let commit = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "commit",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("message", string_list(&["initial"])),
            ("author", optional_string(None)),
            ("allow-empty", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: commit_fields,
    }) = commit
    else {
        anyhow::bail!("git commit returned an unexpected result")
    };
    let SchemaValue::String(commit_oid) = &commit_fields[0] else {
        anyhow::bail!("git commit did not return an object id")
    };
    assert_eq!(commit_oid.len(), 40);

    invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/hello.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("index\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "add",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&["hello.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    invoke_filesystem_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/hello.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("worktree\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;

    let index_before_restart = executor
        .get_file_contents(&worker_id, "/workspace/repo/.git/index")
        .await?;

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides()).await?;
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/.git/index")
            .await?,
        index_before_restart,
        "completed replay must preserve the exact staged index"
    );
    let config = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "config",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("key", SchemaValue::String("user.name".to_string())),
            ("value", optional_string(None)),
            ("local", SchemaValue::Bool(true)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: config_fields,
    }) = config
    else {
        anyhow::bail!("git config returned an unexpected result")
    };
    assert_eq!(
        config_fields[0],
        SchemaValue::String("user.name".to_string())
    );
    assert_eq!(config_fields[1], optional_string(Some("Integration Test")));
    assert_eq!(config_fields[2], SchemaValue::Option { inner: None });
    assert_eq!(config_fields[3], SchemaValue::Bool(false));

    let status = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "status",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&[])),
            ("short", SchemaValue::Bool(false)),
            ("porcelain", SchemaValue::String("v1".to_string())),
            ("null", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: status_fields,
    }) = status
    else {
        anyhow::bail!("git status returned an unexpected result")
    };
    let SchemaValue::List { elements } = &status_fields[0] else {
        anyhow::bail!("git status did not return an entry list")
    };
    assert_eq!(elements.len(), 1);
    let SchemaValue::Record {
        fields: status_entry_fields,
    } = &elements[0]
    else {
        anyhow::bail!("git status did not return a status entry")
    };
    assert_eq!(
        status_entry_fields[0],
        SchemaValue::String("hello.txt".to_string())
    );
    assert_eq!(
        status_entry_fields[3],
        SchemaValue::String("MM".to_string())
    );
    let head: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/HEAD"),
        )
        .await?
        .into_typed()?;
    assert_eq!(head, "ref: refs/heads/main\n");
    let branch_tip: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/refs/heads/main"),
        )
        .await?
        .into_typed()?;
    assert_eq!(branch_tip.trim(), commit_oid);

    let log = invoke_git_tool_argv_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        &["-C", "/workspace/repo", "log", "-n", "1", "--oneline"],
    )
    .await?;
    let Some(SchemaValue::Record { fields: log_fields }) = log else {
        anyhow::bail!("git log returned an unexpected result")
    };
    assert_eq!(
        log_fields[1],
        SchemaValue::String(format!("{} initial\n", &commit_oid[..7]))
    );

    let cached_diff = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "diff",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("from", optional_string(None)),
            ("to", optional_string(None)),
            ("paths", string_list(&["hello.txt"])),
            ("unified", SchemaValue::F64(3.0)),
            ("cached", SchemaValue::Bool(true)),
            ("name-only", SchemaValue::Bool(false)),
            ("stat", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: cached_diff_fields,
    }) = cached_diff
    else {
        anyhow::bail!("git diff --cached returned an unexpected result")
    };
    let SchemaValue::String(cached_patch) = &cached_diff_fields[0] else {
        anyhow::bail!("git diff --cached did not return a patch")
    };
    assert!(cached_patch.contains("-hello\n+index"));

    let diff = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "diff",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("from", optional_string(None)),
            ("to", optional_string(None)),
            ("paths", string_list(&["hello.txt"])),
            ("unified", SchemaValue::F64(3.0)),
            ("cached", SchemaValue::Bool(false)),
            ("name-only", SchemaValue::Bool(false)),
            ("stat", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record {
        fields: diff_fields,
    }) = diff
    else {
        anyhow::bail!("git diff returned an unexpected result")
    };
    let SchemaValue::String(patch) = &diff_fields[0] else {
        anyhow::bail!("git diff did not return a patch")
    };
    assert!(patch.contains("-index\n+worktree"));

    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "checkout",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("new-branch", optional_string(Some("persisted-state"))),
            ("detach", SchemaValue::Bool(false)),
            ("ref", optional_string(None)),
            ("paths", string_list(&[])),
        ]),
    )
    .await?;
    let feature_head: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/HEAD"),
        )
        .await?
        .into_typed()?;
    assert_eq!(feature_head, "ref: refs/heads/persisted-state\n");
    let preserved_worktree: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/hello.txt"),
        )
        .await?
        .into_typed()?;
    assert_eq!(preserved_worktree, "worktree\n");

    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "checkout",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("new-branch", optional_string(None)),
            ("detach", SchemaValue::Bool(false)),
            ("ref", optional_string(None)),
            ("paths", string_list(&["hello.txt"])),
        ]),
    )
    .await?;
    let restored: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/hello.txt"),
        )
        .await?
        .into_typed()?;
    assert_eq!(restored, "index\n");

    invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "checkout",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("new-branch", optional_string(None)),
            ("detach", SchemaValue::Bool(false)),
            ("ref", optional_string(Some("main"))),
            ("paths", string_list(&[])),
        ]),
    )
    .await?;
    let main_head: String = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "read_owner_file",
            data_value!("/workspace/repo/.git/HEAD"),
        )
        .await?
        .into_typed()?;
    assert_eq!(main_head, "ref: refs/heads/main\n");
    Ok(())
}

struct GitToolHarness {
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    caller_component: golem_common::model::component::ComponentDto,
    worker_id: golem_common::model::OwnedAgentId,
    fingerprint: golem_common::model::AgentFingerprint,
    caller: golem_common::model::caller::Caller,
    git_definition: golem_common::schema::tool::Tool,
    filesystem_definitions: BTreeMap<ToolName, golem_common::schema::tool::Tool>,
}

async fn start_git_tool_harness(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    filesystem_tools: &PrecompiledComponent,
    git_tool: &PrecompiledComponent,
    instance_name: &str,
) -> anyhow::Result<GitToolHarness> {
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
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let filesystem_component = executor
        .component_dep(&context.default_environment_id, filesystem_tools)
        .store()
        .await?;
    let git_component = executor
        .component_dep(&context.default_environment_id, git_tool)
        .store()
        .await?;
    let filesystem_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", filesystem_tools.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
        false,
        true,
    )
    .await?;
    let git_definition = git_metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("git"))
        .expect("git component exports the git tool")
        .clone();
    let filesystem_definitions = filesystem_metadata
        .tools
        .iter()
        .map(|definition| {
            (
                ToolName::try_from(definition.name().unwrap()).unwrap(),
                definition.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();

    let mut deployment = ToolDeployment::new(context.account_id, &git_component)
        .tools(git_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    let filesystem_deployment = ToolDeployment::new(context.account_id, &filesystem_component)
        .tools(filesystem_metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    deployment
        .registered_tools
        .extend(filesystem_deployment.registered_tools);
    for (owner, bindings) in filesystem_deployment.tool_bindings {
        deployment
            .tool_bindings
            .entry(owner)
            .or_default()
            .extend(bindings);
    }
    for bindings in deployment.tool_bindings.values_mut() {
        for binding in bindings.values_mut() {
            binding.filesystem_access = ToolFilesystemAccess::Allowed;
        }
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let agent_id = agent_key!("ToolStreamingCaller", instance_name);
    let worker_id = executor.start_agent(&caller_component.id, agent_id).await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    Ok(GitToolHarness {
        context,
        environment_state,
        executor,
        caller_component,
        worker_id,
        fingerprint,
        caller,
        git_definition,
        filesystem_definitions,
    })
}

async fn initialize_git_harness(harness: &GitToolHarness, branch: &str) -> anyhow::Result<()> {
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "init",
        BTreeMap::from([
            ("working-directory", string_list(&[])),
            ("cwd", SchemaValue::String("/".to_string())),
            ("directory", optional_string(Some("workspace/repo"))),
            ("initial-branch", optional_string(Some(branch))),
        ]),
    )
    .await?;
    for (key, value) in [
        ("user.name", "Recovery Test"),
        ("user.email", "recovery@example.com"),
    ] {
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "config",
            BTreeMap::from([
                ("working-directory", string_list(&["/workspace/repo"])),
                ("cwd", SchemaValue::String("/".to_string())),
                ("key", SchemaValue::String(key.to_string())),
                ("value", optional_string(Some(value))),
                ("local", SchemaValue::Bool(true)),
            ]),
        )
        .await?;
    }
    Ok(())
}

fn git_commit_oid(value: Option<SchemaValue>) -> anyhow::Result<String> {
    let Some(SchemaValue::Record { fields }) = value else {
        anyhow::bail!("git commit returned an unexpected result")
    };
    let Some(SchemaValue::String(oid)) = fields.first() else {
        anyhow::bail!("git commit did not return an object id")
    };
    Ok(oid.clone())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_tool_serializes_filesystem_calls_and_cancels_queued_mutation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-tool-concurrency",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let cwd = string_list(&["/workspace/repo"]);
    let cancelled_key = IdempotencyKey::fresh();
    let cancelled_id = harness
        .executor
        .finalized_invocation_key(
            &harness.worker_id.agent_id,
            &golem_common::model::InvocationRequestKey::Internal(cancelled_key.clone()),
            "tool:git/config",
        )
        .await?;

    {
        let mut active_git_gate = harness
            .executor
            .gate_next_entity_body_start(&harness.worker_id.agent_id);
        let active_git = invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "status",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("paths", string_list(&[])),
                ("short", SchemaValue::Bool(true)),
                ("porcelain", SchemaValue::String("v1".to_string())),
                ("null", SchemaValue::Bool(false)),
            ]),
        );
        tokio::pin!(active_git);
        tokio::select! {
            () = active_git_gate.entered() => {}
            result = &mut active_git => anyhow::bail!("gated git status settled before entering its body: {result:?}"),
        }

        let filesystem_write = invoke_filesystem_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.filesystem_definitions,
            "write-file",
            filesystem_tool_input(vec![
                (
                    "path",
                    SchemaType::string(),
                    SchemaValue::String("workspace/repo/serialized.txt".to_string()),
                ),
                (
                    "content",
                    SchemaType::string(),
                    SchemaValue::String("serialized\n".to_string()),
                ),
                (
                    "create-parent-directories",
                    SchemaType::bool(),
                    SchemaValue::Bool(false),
                ),
            ]),
        );
        tokio::pin!(filesystem_write);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut filesystem_write)
                .await
                .is_err(),
            "filesystem tool must wait behind a filesystem-capable Git body on the same owner"
        );

        let cancelled_config = invoke_git_tool_success_with_key(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            cancelled_key.clone(),
            harness.caller.clone(),
            &harness.git_definition,
            "config",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("key", SchemaValue::String("user.name".to_string())),
                ("value", optional_string(Some("Cancelled Name"))),
                ("local", SchemaValue::Bool(true)),
            ]),
        );
        tokio::pin!(cancelled_config);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut cancelled_config)
                .await
                .is_err(),
            "queued Git config must remain pending behind the active Git body"
        );
        assert!(
            harness
                .executor
                .cancel_invocation(&harness.worker_id, &cancelled_id)
                .await?,
            "queued Git invocation must be cancellable"
        );
        active_git_gate.release();
        active_git.await?;
        filesystem_write.await?;
    }

    let oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().any(|entry| {
        matches!(
            &entry.entry,
            PublicOplogEntry::CancelPendingInvocation(params)
                if params.invocation_id == cancelled_id
        )
    }));
    assert_eq!(
        harness
            .executor
            .get_file_contents(&harness.worker_id, "/workspace/repo/serialized.txt")
            .await?
            .as_ref(),
        b"serialized\n"
    );
    let config = invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller,
        &harness.git_definition,
        "config",
        BTreeMap::from([
            ("working-directory", cwd),
            ("cwd", SchemaValue::String("/".to_string())),
            ("key", SchemaValue::String("user.name".to_string())),
            ("value", optional_string(None)),
            ("local", SchemaValue::Bool(true)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record { fields }) = config else {
        anyhow::bail!("git config after cancellation returned an unexpected result")
    };
    assert_eq!(fields[1], optional_string(Some("Recovery Test")));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_tool_commit_recovers_after_body_before_terminal_and_owners_are_isolated(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-tool-crash",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let cwd = string_list(&["/workspace/repo"]);

    let baseline_oid = git_commit_oid(
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "commit",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("message", string_list(&["baseline"])),
                ("author", optional_string(None)),
                ("allow-empty", SchemaValue::Bool(true)),
            ]),
        )
        .await?,
    )?;
    invoke_filesystem_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/recovered.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("recovered\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "add",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("paths", string_list(&["recovered.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;

    let mut completion = harness
        .executor
        .gate_next_live_entity_body_completion(&harness.worker_id.agent_id, "git");
    let key = IdempotencyKey::fresh();
    {
        let mut commit = Box::pin(invoke_git_tool_success_with_key(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            key.clone(),
            harness.caller.clone(),
            &harness.git_definition,
            "commit",
            BTreeMap::from([
                ("working-directory", cwd.clone()),
                ("cwd", SchemaValue::String("/".to_string())),
                ("message", string_list(&["survives terminal crash"])),
                ("author", optional_string(None)),
                ("allow-empty", SchemaValue::Bool(false)),
            ]),
        ));
        tokio::select! {
            () = completion.entered() => {}
            result = &mut commit => anyhow::bail!("git commit settled before its completion checkpoint: {result:?}"),
        }
        harness
            .executor
            .commit_oplog(&harness.worker_id.agent_id)
            .await?;
    }
    let oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    let entity_start = oplog
        .iter()
        .rev()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("Git commit has an entity Start");
    assert!(oplog.iter().all(|entry| {
        !matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == entity_start)
            && !matches!(&entry.entry, PublicOplogEntry::Cancelled(params) if params.start_index == entity_start)
    }));

    harness
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    drop(completion);
    let GitToolHarness {
        context,
        environment_state,
        executor,
        caller_component,
        worker_id,
        fingerprint,
        caller,
        git_definition,
        filesystem_definitions,
    } = harness;
    drop(executor);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state),
            ..Default::default()
        },
    )
    .await?;
    let recovered_oid = git_commit_oid(
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            invoke_git_tool_success_with_key(
                &executor,
                &worker_id.agent_id,
                fingerprint,
                key,
                caller.clone(),
                &git_definition,
                "commit",
                BTreeMap::from([
                    ("working-directory", cwd.clone()),
                    ("cwd", SchemaValue::String("/".to_string())),
                    ("message", string_list(&["survives terminal crash"])),
                    ("author", optional_string(None)),
                    ("allow-empty", SchemaValue::Bool(false)),
                ]),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Git commit recovery timed out"))??,
    )?;
    let recovered_ref = String::from_utf8(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/.git/refs/heads/main")
            .await?
            .to_vec(),
    )?;
    assert_eq!(recovered_oid, recovered_ref.trim());
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/recovered.txt")
            .await?
            .as_ref(),
        b"recovered\n"
    );
    let log = invoke_git_tool_success(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &git_definition,
        "log",
        BTreeMap::from([
            ("working-directory", cwd.clone()),
            ("cwd", SchemaValue::String("/".to_string())),
            ("ref", optional_string(None)),
            ("max-count", SchemaValue::F64(2.0)),
            ("oneline", SchemaValue::Bool(true)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record { fields: log_fields }) = log else {
        anyhow::bail!("git log returned an unexpected result")
    };
    let SchemaValue::List { elements } = &log_fields[0] else {
        anyhow::bail!("git log did not return commits")
    };
    assert_eq!(elements.len(), 2);
    let commit_oids = elements
        .iter()
        .map(|entry| match entry {
            SchemaValue::Record { fields } => match &fields[0] {
                SchemaValue::String(oid) => Ok(oid.as_str()),
                _ => anyhow::bail!("log entry did not contain an object id"),
            },
            _ => anyhow::bail!("log entry was not a record"),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(commit_oids, [recovered_oid.as_str(), baseline_oid.as_str()]);

    let isolated_id = agent_key!("ToolStreamingCaller", "git-tool-other-owner");
    let isolated_worker = executor
        .start_agent(&caller_component.id, isolated_id)
        .await?;
    let isolated_fingerprint = executor
        .get_worker_metadata(&isolated_worker)
        .await?
        .fingerprint;
    invoke_git_tool_success(
        &executor,
        &isolated_worker.agent_id,
        isolated_fingerprint,
        caller.clone(),
        &git_definition,
        "init",
        BTreeMap::from([
            ("working-directory", string_list(&[])),
            ("cwd", SchemaValue::String("/".to_string())),
            ("directory", optional_string(Some("workspace/repo"))),
            ("initial-branch", optional_string(Some("isolated"))),
        ]),
    )
    .await?;
    invoke_filesystem_tool_success(
        &executor,
        &isolated_worker.agent_id,
        isolated_fingerprint,
        caller,
        &filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/isolated.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("isolated\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    assert!(
        executor
            .get_file_contents(&worker_id, "/workspace/repo/isolated.txt")
            .await
            .is_err()
    );
    assert!(
        executor
            .get_file_contents(&isolated_worker, "/workspace/repo/recovered.txt")
            .await
            .is_err()
    );
    Ok(())
}

#[test]
async fn builtin_git_tool_runtime_provides_wasi_http(
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let engine = Engine::new(&create_wasmtime_config_without_fs_cache())?;
    let component = Component::from_file(
        &engine,
        deps.component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
    )?;
    let imports = component
        .component_type()
        .imports(&engine)
        .map(|(name, _)| name.to_string())
        .collect::<Vec<_>>();

    assert!(
        imports.iter().any(|name| name.starts_with("wasi:http/")),
        "Git tool must import wasi:http for all future network transport; imports: {imports:?}"
    );
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", git_tool.wasm_name)),
        false,
        true,
    )
    .await?;
    let definition = metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("git"))
        .expect("git component exports the git tool");
    let fetch = definition
        .command_index_by_path(&["fetch".to_string()])
        .expect("git exports fetch");
    let annotations = definition.commands.nodes[fetch]
        .body
        .as_ref()
        .expect("fetch has a body")
        .annotations
        .as_ref()
        .expect("fetch has annotations");
    assert!(
        annotations.destructive,
        "fetch can prune refs or forcibly replace branch and tag refs"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn git_network_probe_transfers_authenticated_pack_over_wasi_http(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("git_network_probe")] probe: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use base64::Engine as _;

    #[derive(FromSchema)]
    struct Prepared {
        oid: String,
        pack: String,
    }
    #[derive(FromSchema)]
    struct Transferred {
        oid: String,
        contents: String,
    }

    fn pkt_line(payload: &str) -> String {
        format!("{:04x}{payload}", payload.len() + 4)
    }

    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, TestExecutorOverrides::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, probe)
        .store()
        .await?;
    let agent_id = agent_key!("GitNetworkProbe", "web-transport");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let prepared: Prepared = executor
        .invoke_and_await_agent(&component, &agent_id, "prepare", data_value!())
        .await?
        .into_typed()?;
    let oid = prepared.oid;
    let mut transfer = pkt_line("NAK\n").into_bytes();
    let pack = base64::engine::general_purpose::STANDARD.decode(prepared.pack)?;
    transfer.extend(format!("{:04x}", pack.len() + 5).into_bytes());
    transfer.push(1);
    transfer.extend(pack);
    transfer.extend(b"0000");
    let advertisement = format!(
        "{}0000{}{}0000",
        pkt_line("# service=git-upload-pack\n"),
        pkt_line(&format!(
            "{oid} HEAD\0symref=HEAD:refs/heads/main side-band-64k agent=golem-test\n"
        )),
        pkt_line(&format!("{oid} refs/heads/main\n"))
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let expected_want = format!("want {oid}");
    let pushed = Arc::new(std::sync::Mutex::new(None::<(String, Vec<u8>)>));
    let pushed_for_discovery = pushed.clone();
    let pushed_for_download = pushed.clone();
    let pushed_for_upload = pushed.clone();
    let interrupted_push_requests = Arc::new(AtomicUsize::new(0));
    let interrupted_push_requests_for_server = interrupted_push_requests.clone();
    let recovery_downloads = Arc::new(AtomicUsize::new(0));
    let recovery_downloads_for_server = recovery_downloads.clone();
    let recovery_started = Arc::new(tokio::sync::Notify::new());
    let recovery_started_for_server = recovery_started.clone();
    let cancelled_started = Arc::new(tokio::sync::Notify::new());
    let cancelled_started_for_server = cancelled_started.clone();
    let recovery_disposed = tokio_util::sync::CancellationToken::new();
    let recovery_disposed_for_server = recovery_disposed.clone();
    let cancelled_disposed = tokio_util::sync::CancellationToken::new();
    let cancelled_disposed_for_server = cancelled_disposed.clone();
    let server = tokio::spawn(async move {
        let route = Router::new()
            .route(
                "/{repository}/info/refs",
                get(move |request: Request| {
                    let advertisement = advertisement.clone();
                    let pushed = pushed_for_discovery.clone();
                    async move {
                        let expected = request
                            .uri()
                            .path()
                            .starts_with("/authenticated.git/")
                            .then_some("Bearer transport-test-token");
                        assert_eq!(
                            request
                                .headers()
                                .get("authorization")
                                .map(|value| value.to_str().unwrap()),
                            expected
                        );
                        if request.uri().query() == Some("service=git-receive-pack") {
                            let receive = format!(
                                "{}0000{}0000",
                                pkt_line("# service=git-receive-pack\n"),
                                pkt_line(&format!(
                                    "{} refs/heads/main\0report-status side-band-64k delete-refs atomic\n",
                                    "0".repeat(40)
                                )),
                            );
                            return Response::builder()
                                .header(
                                    "content-type",
                                    "application/x-git-receive-pack-advertisement",
                                )
                                .body(Body::from(receive))
                                .unwrap();
                        }
                        assert_eq!(request.uri().query(), Some("service=git-upload-pack"));
                        let advertisement = if request.uri().path().starts_with("/pushed.git/") {
                            let pushed = pushed.lock().unwrap();
                            let (oid, _) = pushed.as_ref().expect("push must have uploaded a pack");
                            format!(
                                "{}0000{}{}0000",
                                pkt_line("# service=git-upload-pack\n"),
                                pkt_line(&format!(
                                    "{oid} HEAD\0symref=HEAD:refs/heads/fresh side-band-64k\n"
                                )),
                                pkt_line(&format!("{oid} refs/heads/fresh\n")),
                            )
                        } else {
                            advertisement
                        };
                        Response::builder()
                            .header(
                                "content-type",
                                "application/x-git-upload-pack-advertisement",
                            )
                            .body(Body::from(advertisement))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/{repository}/git-upload-pack",
                post(move |request: Request| {
                    let transfer = transfer.clone();
                    let expected_want = expected_want.clone();
                    let pushed = pushed_for_download.clone();
                    let recovery_downloads = recovery_downloads_for_server.clone();
                    let recovery_started = recovery_started_for_server.clone();
                    let cancelled_started = cancelled_started_for_server.clone();
                    let recovery_disposed = recovery_disposed_for_server.clone();
                    let cancelled_disposed = cancelled_disposed_for_server.clone();
                    async move {
                        let downloading_push = request.uri().path().starts_with("/pushed.git/");
                        let recovering = request.uri().path().starts_with("/recover.git/");
                        let cancelling = request.uri().path().starts_with("/cancelled.git/");
                        let expected = request
                            .uri()
                            .path()
                            .starts_with("/authenticated.git/")
                            .then_some("Bearer transport-test-token");
                        assert_eq!(
                            request
                                .headers()
                                .get("authorization")
                                .map(|value| value.to_str().unwrap()),
                            expected
                        );
                        let request_body = axum::body::to_bytes(request.into_body(), 65536)
                            .await
                            .unwrap();
                        let (transfer, expected_want) = if downloading_push {
                            let pushed = pushed.lock().unwrap();
                            let (oid, pack) = pushed.as_ref().unwrap();
                            let mut transfer = pkt_line("NAK\n").into_bytes();
                            transfer.extend(format!("{:04x}", pack.len() + 5).into_bytes());
                            transfer.push(1);
                            transfer.extend(pack);
                            transfer.extend(b"0000");
                            (transfer, format!("want {oid}"))
                        } else {
                            (transfer, expected_want)
                        };
                        assert!(String::from_utf8_lossy(&request_body).contains(&expected_want));
                        assert!(String::from_utf8_lossy(&request_body).contains("side-band-64k"));
                        if cancelling
                            || (recovering
                                && recovery_downloads.fetch_add(1, Ordering::SeqCst) == 0)
                        {
                            let (started, disposed) = if cancelling {
                                (cancelled_started, cancelled_disposed)
                            } else {
                                (recovery_started, recovery_disposed)
                            };
                            let prefix = transfer[..transfer.len() / 2].to_vec();
                            let stream = futures::stream::unfold(
                                (Some(prefix), started, disposed.drop_guard()),
                                |(prefix, started, guard)| async move {
                                    if let Some(prefix) = prefix {
                                        started.notify_one();
                                        Some((
                                            Ok::<_, std::io::Error>(prefix),
                                            (None, started, guard),
                                        ))
                                    } else {
                                        std::future::pending().await
                                    }
                                },
                            );
                            return Response::builder()
                                .header("content-type", "application/x-git-upload-pack-result")
                                .body(Body::from_stream(stream))
                                .unwrap();
                        }
                        Response::builder()
                            .header("content-type", "application/x-git-upload-pack-result")
                            .body(Body::from(transfer))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/{repository}/git-receive-pack",
                post(move |request: Request| {
                    let pushed = pushed_for_upload.clone();
                    let interrupted_push_requests = interrupted_push_requests_for_server.clone();
                    async move {
                        let interrupt_response =
                            request.uri().path().starts_with("/interrupted.git/");
                        assert_eq!(
                            request.headers()["content-type"],
                            "application/x-git-receive-pack-request"
                        );
                        let bytes = axum::body::to_bytes(request.into_body(), 65536)
                            .await
                            .unwrap();
                        let line_len =
                            usize::from_str_radix(std::str::from_utf8(&bytes[..4]).unwrap(), 16)
                                .unwrap();
                        let command = std::str::from_utf8(&bytes[4..line_len]).unwrap();
                        let fields = command.split_whitespace().collect::<Vec<_>>();
                        assert_eq!(fields[0], "0".repeat(40));
                        let oid = fields[1].to_string();
                        assert_eq!(fields[2].split('\0').next(), Some("refs/heads/fresh"));
                        assert!(!command.contains("atomic"));
                        let capabilities = command.split('\0').nth(1).unwrap();
                        assert!(capabilities.split_whitespace().any(|cap| cap == "report-status"));
                        assert!(capabilities.split_whitespace().any(|cap| cap == "side-band-64k"));
                        assert_eq!(&bytes[line_len..line_len + 4], b"0000");
                        let pack = bytes[line_len + 4..].to_vec();
                        assert_eq!(&pack[..4], b"PACK");
                        *pushed.lock().unwrap() = Some((oid, pack));
                        if interrupt_response {
                            interrupted_push_requests.fetch_add(1, Ordering::SeqCst);
                            let stream = futures::stream::unfold(false, |sent| async move {
                                if sent {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                    Some((
                                        Err(std::io::Error::new(
                                            std::io::ErrorKind::ConnectionReset,
                                            "response interrupted after accepting push",
                                        )),
                                        true,
                                    ))
                                } else {
                                    Some((
                                        Ok(Bytes::from(pkt_line(&format!(
                                            "\x01{}",
                                            pkt_line("unpack ok\n")
                                        )))),
                                        true,
                                    ))
                                }
                            });
                            return Response::builder()
                                .header("content-type", "application/x-git-receive-pack-result")
                                .body(Body::from_stream(stream))
                                .unwrap();
                        }
                        Response::builder()
                            .header("content-type", "application/x-git-receive-pack-result")
                            .body(Body::from(format!(
                                "{}0000",
                                pkt_line(&format!(
                                    "\x01{}{}0000",
                                    pkt_line("unpack ok\n"),
                                    pkt_line("ok refs/heads/fresh\n")
                                ))
                            )))
                            .unwrap()
                    }
                }),
            );
        axum::serve(listener, route).await.unwrap();
    });

    let transferred: Transferred = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "transfer",
            data_value!(
                format!("http://localhost:{port}/authenticated.git"),
                "transport-test-token"
            ),
        )
        .await?
        .into_typed()?;
    assert_eq!(transferred.oid, oid);
    assert_eq!(transferred.contents, "actual smart-HTTP pack transfer\n");

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    for function_name in ["http::client::send", "http::types::response::consume-body"] {
        let starts = oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name == function_name)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            starts.len(),
            2,
            "expected discovery and transfer {function_name} calls"
        );
        for start in starts {
            assert!(oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == start.oplog_index)
            }));
        }
    }
    assert!(oplog.iter().all(|entry| {
        !matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name.starts_with("sockets::"))
    }));

    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-tool-pack-transfer",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let clone_fields = |url: String, directory: &str| {
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace"])),
            ("repository", SchemaValue::String(url)),
            ("directory", optional_string(Some(directory))),
            ("origin", optional_string(None)),
            ("branch", optional_string(None)),
            ("depth", SchemaValue::Option { inner: None }),
            ("single-branch", SchemaValue::Bool(false)),
            ("no-single-branch", SchemaValue::Bool(false)),
            ("no-checkout", SchemaValue::Bool(false)),
            ("tags", SchemaValue::Bool(false)),
            ("no-tags", SchemaValue::Bool(false)),
        ])
    };
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "clone",
        clone_fields(format!("http://localhost:{port}/repo.git"), "clone"),
    )
    .await?;
    for (file, expected) in [
        ("file.txt", "actual smart-HTTP pack transfer\n".to_string()),
        (".git/refs/heads/main", format!("{oid}\n")),
        (".git/refs/remotes/origin/main", format!("{oid}\n")),
        (
            ".git/refs/remotes/origin/HEAD",
            "ref: refs/remotes/origin/main\n".to_string(),
        ),
    ] {
        assert_eq!(
            harness
                .executor
                .get_file_contents(&harness.worker_id, &format!("/workspace/clone/{file}"))
                .await?
                .as_ref(),
            expected.as_bytes(),
            "cloned {file}"
        );
    }
    let recovery_url = format!("http://localhost:{port}/recover.git");
    {
        let recovery = invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "clone",
            clone_fields(recovery_url, "recovered"),
        );
        tokio::pin!(recovery);
        tokio::select! {
            result = &mut recovery => anyhow::bail!("clone settled before the partial download gate: {result:?}"),
            started = tokio::time::timeout(Duration::from_secs(30), recovery_started.notified()) => { started?; }
        }
        harness.executor.simulated_crash(&harness.worker_id).await?;
        let evidence = tokio::time::timeout(Duration::from_secs(30), &mut recovery)
            .await
            .context("clone did not recover from a partial download")??;
        assert!(evidence.is_some());
    }
    tokio::time::timeout(Duration::from_secs(5), recovery_disposed.cancelled()).await?;
    assert_eq!(recovery_downloads.load(Ordering::SeqCst), 2);
    for (file, expected) in [
        ("file.txt", "actual smart-HTTP pack transfer\n".to_string()),
        (".git/refs/heads/main", format!("{oid}\n")),
        (".git/refs/remotes/origin/main", format!("{oid}\n")),
    ] {
        assert_eq!(
            harness
                .executor
                .get_file_contents(&harness.worker_id, &format!("/workspace/recovered/{file}"))
                .await?
                .as_ref(),
            expected.as_bytes(),
            "recovered {file}"
        );
    }

    let caller_agent = agent_key!("ToolStreamingCaller", "git-tool-pack-transfer");
    let gate = harness
        .executor
        .invoke_and_await_agent(
            &harness.caller_component,
            &caller_agent,
            "native_veto_gate",
            data_value!(),
        )
        .await?
        .into_return_value()
        .expect("cancellation promise");
    let gate_promise_id = PromiseId::from_value(&gate)?;
    {
        let cancellation = harness.executor.invoke_and_await_agent(
            &harness.caller_component,
            &caller_agent,
            "cancel_git_clone",
            crate::raw_params(vec![
                SchemaValue::String("/workspace".to_string()),
                SchemaValue::String(format!("http://localhost:{port}/cancelled.git")),
                SchemaValue::String("cancelled".to_string()),
                gate,
            ]),
        );
        tokio::pin!(cancellation);
        tokio::select! {
            result = &mut cancellation => anyhow::bail!("clone cancellation settled before the download gate: {result:?}"),
            started = tokio::time::timeout(Duration::from_secs(30), cancelled_started.notified()) => { started?; }
        }
        harness
            .executor
            .complete_promise(
                &harness.executor.context.default_environment_id,
                &gate_promise_id,
                vec![],
            )
            .await?;
        let cancelled: bool = tokio::time::timeout(Duration::from_secs(30), &mut cancellation)
            .await
            .context("active clone cancellation did not settle")??
            .into_typed()?;
        assert!(
            cancelled,
            "active tool cancellation must select the typed RPC Cancelled result"
        );
    }
    tokio::time::timeout(Duration::from_secs(5), cancelled_disposed.cancelled()).await?;
    for path in ["refs/heads/main", "refs/remotes/origin/main"] {
        assert!(
            harness
                .executor
                .get_file_contents(
                    &harness.worker_id,
                    &format!("/workspace/cancelled/.git/{path}")
                )
                .await
                .is_err(),
            "a cancelled partial pack must not publish {path}"
        );
    }
    let usable = invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "status",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/recovered"])),
            ("paths", string_list(&[])),
            ("short", SchemaValue::Bool(true)),
            ("porcelain", SchemaValue::String("v1".to_string())),
            ("null", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let Some(SchemaValue::Record { fields }) = usable else {
        anyhow::bail!("expected status result after cancellation");
    };
    assert!(matches!(&fields[0], SchemaValue::List { elements } if elements.is_empty()));
    invoke_filesystem_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.filesystem_definitions,
        "write-file",
        filesystem_tool_input(vec![
            (
                "path",
                SchemaType::string(),
                SchemaValue::String("workspace/repo/file.txt".to_string()),
            ),
            (
                "content",
                SchemaType::string(),
                SchemaValue::String("pushed over wasi-http\n".to_string()),
            ),
            (
                "create-parent-directories",
                SchemaType::bool(),
                SchemaValue::Bool(false),
            ),
        ]),
    )
    .await?;
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "add",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/repo"])),
            ("paths", string_list(&["file.txt"])),
            ("all", SchemaValue::Bool(false)),
            ("update", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    let pushed_oid = git_commit_oid(
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "commit",
            BTreeMap::from([
                ("cwd", SchemaValue::String("/".to_string())),
                ("working-directory", string_list(&["/workspace/repo"])),
                ("message", string_list(&["push fixture"])),
                ("author", optional_string(None)),
                ("allow-empty", SchemaValue::Bool(false)),
            ]),
        )
        .await?,
    )?;
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "push",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/repo"])),
            (
                "remote",
                optional_string(Some(&format!("http://localhost:{port}/repo.git"))),
            ),
            ("refspecs", string_list(&["main:refs/heads/fresh"])),
            ("set-upstream", SchemaValue::Bool(false)),
            ("delete", SchemaValue::Bool(false)),
            ("tags", SchemaValue::Bool(false)),
            ("all", SchemaValue::Bool(false)),
            ("force", SchemaValue::Bool(false)),
            ("force-with-lease", SchemaValue::Bool(false)),
            ("lease", optional_string(None)),
            ("atomic", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    assert_eq!(pushed.lock().unwrap().as_ref().unwrap().0, pushed_oid);
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "clone",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace"])),
            (
                "repository",
                SchemaValue::String(format!("http://localhost:{port}/pushed.git")),
            ),
            ("directory", optional_string(Some("roundtrip"))),
            ("origin", optional_string(None)),
            ("branch", optional_string(None)),
            ("depth", SchemaValue::Option { inner: None }),
            ("single-branch", SchemaValue::Bool(false)),
            ("no-single-branch", SchemaValue::Bool(false)),
            ("no-checkout", SchemaValue::Bool(false)),
            ("tags", SchemaValue::Bool(false)),
            ("no-tags", SchemaValue::Bool(false)),
        ]),
    )
    .await?;
    for (file, expected) in [
        ("file.txt", "pushed over wasi-http\n".to_string()),
        (".git/refs/heads/fresh", format!("{pushed_oid}\n")),
    ] {
        assert_eq!(
            harness
                .executor
                .get_file_contents(&harness.worker_id, &format!("/workspace/roundtrip/{file}"))
                .await?
                .as_ref(),
            expected.as_bytes()
        );
    }
    let interrupted_fields = BTreeMap::from([
        ("cwd", SchemaValue::String("/".to_string())),
        ("working-directory", string_list(&["/workspace/repo"])),
        (
            "remote",
            optional_string(Some(&format!("http://localhost:{port}/interrupted.git"))),
        ),
        ("refspecs", string_list(&["main:refs/heads/fresh"])),
        ("set-upstream", SchemaValue::Bool(false)),
        ("delete", SchemaValue::Bool(false)),
        ("tags", SchemaValue::Bool(false)),
        ("all", SchemaValue::Bool(false)),
        ("force", SchemaValue::Bool(false)),
        ("force-with-lease", SchemaValue::Bool(false)),
        ("lease", optional_string(None)),
        ("atomic", SchemaValue::Bool(false)),
        ("authentication", SchemaValue::Option { inner: None }),
    ]);
    let push_path = vec!["push".to_string()];
    let push_model = harness.git_definition.canonical_input_model(
        harness
            .git_definition
            .command_index_by_path(&push_path)
            .unwrap(),
    )?;
    let push_input = TypedSchemaValue::new(
        push_model.record_schema,
        SchemaValue::Record {
            fields: push_model
                .fields
                .iter()
                .map(|field| interrupted_fields[field.name.as_str()].clone())
                .collect(),
        },
    );
    let interrupted_key = IdempotencyKey::fresh();
    let interrupted = tokio::time::timeout(
        Duration::from_secs(30),
        harness.executor.invoke_external_tool(
            &harness.worker_id.agent_id,
            harness.fingerprint,
            interrupted_key.clone(),
            ToolName::try_from("git").unwrap(),
            push_path.clone(),
            push_input.clone(),
            InvocationContextStack::fresh(),
            harness.caller.clone(),
            None,
        ),
    )
    .await
    .context("interrupted push did not settle")??;
    let AgentInvocationResult::ExternalTool {
        result: Err(SerializableToolRpcError::RemoteToolError(error)),
    } = &interrupted.result
    else {
        anyhow::bail!(
            "expected a remote tool error for the lost push response, got {interrupted:?}"
        );
    };
    assert!(
        matches!(error.as_ref(), SerializableToolError::CustomError(error) if error.name == "git-error")
    );
    assert_eq!(pushed.lock().unwrap().as_ref().unwrap().0, pushed_oid);
    assert_eq!(
        interrupted_push_requests.load(Ordering::SeqCst),
        1,
        "an accepted receive-pack POST must not be blindly retried"
    );
    let status_fields = BTreeMap::from([
        ("cwd", SchemaValue::String("/".to_string())),
        ("working-directory", string_list(&["/workspace/repo"])),
        ("paths", string_list(&[])),
        ("short", SchemaValue::Bool(true)),
        ("porcelain", SchemaValue::String("v1".to_string())),
        ("null", SchemaValue::Bool(false)),
    ]);
    let status = tokio::time::timeout(
        Duration::from_secs(30),
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "status",
            status_fields.clone(),
        ),
    )
    .await
    .context("status after interrupted push did not settle")??;
    let Some(SchemaValue::Record { fields }) = status else {
        anyhow::bail!("expected status result");
    };
    assert!(matches!(&fields[0], SchemaValue::List { elements } if elements.is_empty()));
    harness.executor.simulated_crash(&harness.worker_id).await?;
    let replayed = tokio::time::timeout(
        Duration::from_secs(30),
        harness.executor.invoke_external_tool(
            &harness.worker_id.agent_id,
            harness.fingerprint,
            interrupted_key,
            ToolName::try_from("git").unwrap(),
            push_path,
            push_input,
            InvocationContextStack::fresh(),
            harness.caller.clone(),
            None,
        ),
    )
    .await
    .context("failed push lookup after restart did not settle")??;
    assert_eq!(replayed.result, interrupted.result);
    let status = tokio::time::timeout(
        Duration::from_secs(30),
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "status",
            status_fields,
        ),
    )
    .await
    .context("status after restart did not settle")??;
    let Some(SchemaValue::Record { fields }) = status else {
        anyhow::bail!("expected status after restart");
    };
    assert!(matches!(&fields[0], SchemaValue::List { elements } if elements.is_empty()));
    assert_eq!(interrupted_push_requests.load(Ordering::SeqCst), 1);
    let tool_oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(tool_oplog.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name == "http::client::send")
    }));
    assert!(tool_oplog.iter().all(|entry| {
        !matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name.starts_with("sockets::"))
    }));
    server.abort();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_git_remote_secrets_redirects_and_discovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("filesystem_tools")] filesystem_tools: &PrecompiledComponent,
    #[tagged_as("git_tool")] git_tool: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent_secret::{
        AgentSecretId, AgentSecretRevision, CanonicalAgentSecretPath,
    };
    use golem_common::schema::SecretValuePayload;
    use golem_service_base::model::agent_secret::AgentSecret;

    fn stalled_body(
        bytes: Vec<u8>,
        disposed: &Arc<std::sync::Mutex<Vec<tokio_util::sync::CancellationToken>>>,
    ) -> Body {
        let token = tokio_util::sync::CancellationToken::new();
        disposed.lock().unwrap().push(token.clone());
        let stream = futures::stream::unfold(
            (Some(bytes), token.drop_guard()),
            |(bytes, guard)| async move {
                if let Some(bytes) = bytes {
                    Some((Ok::<_, std::io::Error>(bytes), (None, guard)))
                } else {
                    std::future::pending().await
                }
            },
        );
        Body::from_stream(stream)
    }

    let harness = start_git_tool_harness(
        last_unique_id,
        deps,
        caller,
        filesystem_tools,
        git_tool,
        "git-remote-auth",
    )
    .await?;
    initialize_git_harness(&harness, "main").await?;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let base = format!("http://localhost:{port}");
    let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, bool)>::new()));
    let seen = requests.clone();
    let disposed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let body_disposal = disposed.clone();
    let oid = "1234567890123456789012345678901234567890";
    let tag = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let pkt = |payload: &str| format!("{:04x}{payload}", payload.len() + 4);
    let advertisement = format!(
        "{}0000{}{}{}{}0000",
        pkt("# service=git-upload-pack\n"),
        pkt(&format!("{oid} HEAD\0symref=HEAD:refs/heads/main\n")),
        pkt(&format!("{oid} refs/heads/main\n")),
        pkt(&format!("{tag} refs/tags/v1\n")),
        pkt(&format!("{oid} refs/tags/v1^{{}}\n"))
    );
    let router = Router::new().route(
        "/{repository}/info/refs",
        get(move |Path(repository): Path<String>, request: Request| {
            let seen = seen.clone();
            let advertisement = advertisement.clone();
            let disposed = body_disposal.clone();
            async move {
                let authorized = request.headers().get("authorization").is_some();
                seen.lock().unwrap().push((repository.clone(), authorized));
                let (status, location) = match repository.as_str() {
                    "same" => (
                        302,
                        Some(format!(
                            "http://localhost:{port}/repo/info/refs?service=git-upload-pack"
                        )),
                    ),
                    "cross" => (
                        302,
                        Some(format!(
                            "http://127.0.0.1:{port}/public/info/refs?service=git-upload-pack"
                        )),
                    ),
                    "denied" => (401, None),
                    "repo"
                        if request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            != Some("Bearer transport-secret") =>
                    {
                        (401, None)
                    }
                    _ => (200, None),
                };
                let mut response = Response::builder().status(status).header(
                    "content-type",
                    "application/x-git-upload-pack-advertisement",
                );
                if let Some(location) = location {
                    response = response.header("location", location);
                }
                let body = if repository == "invalid" {
                    stalled_body(b"0011not a service".to_vec(), &disposed)
                } else if repository == "partial" {
                    let prefix = advertisement.split("refs/heads/main\n").next().unwrap();
                    let prefix = format!("{prefix}refs/heads/main\n");
                    let stream = futures::stream::iter([
                        Ok(prefix.into_bytes()),
                        Err(std::io::Error::other("injected body failure")),
                    ]);
                    Body::from_stream(stream)
                } else if status == 200 {
                    Body::from(advertisement)
                } else {
                    stalled_body(b"unused body remains open".to_vec(), &disposed)
                };
                response.body(body).unwrap()
            }
        }),
    );
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    }));

    let command_index = harness
        .git_definition
        .command_index_by_path(&["ls-remote".to_string()])
        .unwrap();
    let model = harness
        .git_definition
        .canonical_input_model(command_index)?;
    let SchemaType::Option { inner, .. } = &model
        .fields
        .iter()
        .find(|field| field.name == "authentication")
        .unwrap()
        .type_
    else {
        anyhow::bail!("expected optional authentication")
    };
    let SchemaType::Secret { spec, .. } = inner.as_ref() else {
        anyhow::bail!("expected opaque authentication secret")
    };
    let secret_type = SchemaGraph {
        defs: model.record_schema.defs.clone(),
        root: *spec.inner.clone(),
    };
    let secret_id = AgentSecretId::new();
    let secret_path = vec!["git-auth".to_string()];
    let secret_value = golem_common::schema::render::from_json_value(
        &secret_type,
        &secret_type.root,
        &serde_json::json!({"origin": base, "bearer": "transport-secret"}),
    )?;
    harness.environment_state.set_agent_secret(AgentSecret {
        id: secret_id,
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: harness.context.default_environment_id,
        path: CanonicalAgentSecretPath(secret_path.clone()),
        revision: AgentSecretRevision::INITIAL,
        secret_type,
        secret_value: Some(secret_value),
    });
    let secret = SchemaValue::Option {
        inner: Some(Box::new(SchemaValue::Secret(SecretValuePayload {
            secret_id: secret_id.0,
            config_key: Some(secret_path),
            version: 0,
            resolved_at: jiff::Timestamp::now(),
            category: None,
        }))),
    };
    let invoke = |repository: &str, heads: bool, tags: bool, symref: bool| {
        invoke_git_tool_success(
            &harness.executor,
            &harness.worker_id.agent_id,
            harness.fingerprint,
            harness.caller.clone(),
            &harness.git_definition,
            "ls-remote",
            BTreeMap::from([
                ("cwd", SchemaValue::String("/".to_string())),
                ("working-directory", string_list(&["/workspace/repo"])),
                ("authentication", secret.clone()),
                (
                    "repository",
                    optional_string(Some(&format!("{base}/{repository}"))),
                ),
                ("heads", SchemaValue::Bool(heads)),
                ("tags", SchemaValue::Bool(tags)),
                ("symref", SchemaValue::Bool(symref)),
            ]),
        )
    };
    for (repository, heads, tags, expected) in [
        (
            "same",
            false,
            false,
            format!(
                "ref: refs/heads/main\tHEAD\n{oid}\tHEAD\n{oid}\trefs/heads/main\n{tag}\trefs/tags/v1\n{oid}\trefs/tags/v1^{{}}\n"
            ),
        ),
        ("cross", true, false, format!("{oid}\trefs/heads/main\n")),
        (
            "repo",
            false,
            true,
            format!("{tag}\trefs/tags/v1\n{oid}\trefs/tags/v1^{{}}\n"),
        ),
    ] {
        let Some(SchemaValue::Record { fields }) = invoke(repository, heads, tags, true).await?
        else {
            anyhow::bail!("expected discovery result")
        };
        assert_eq!(fields[1], SchemaValue::String(expected));
    }
    assert!(
        requests
            .lock()
            .unwrap()
            .contains(&("repo".to_string(), true))
    );
    assert!(
        requests
            .lock()
            .unwrap()
            .contains(&("public".to_string(), false))
    );
    let denied = invoke("denied", false, false, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(denied.contains("noninteractive credentials"));
    assert!(!denied.contains("transport-secret"));
    for repository in ["invalid", "partial"] {
        assert!(invoke(repository, false, false, false).await.is_err());
    }
    let Some(SchemaValue::Record { fields }) = invoke("repo", true, false, false).await? else {
        anyhow::bail!("expected successful discovery after failed response bodies")
    };
    assert_eq!(
        fields[1],
        SchemaValue::String(format!("{oid}\trefs/heads/main\n"))
    );
    invoke_git_tool_success(
        &harness.executor,
        &harness.worker_id.agent_id,
        harness.fingerprint,
        harness.caller.clone(),
        &harness.git_definition,
        "config",
        BTreeMap::from([
            ("cwd", SchemaValue::String("/".to_string())),
            ("working-directory", string_list(&["/workspace/repo"])),
            ("local", SchemaValue::Bool(true)),
            (
                "key",
                SchemaValue::String("http.followRedirects".to_string()),
            ),
            ("value", optional_string(Some("false"))),
        ]),
    )
    .await?;
    let before = requests.lock().unwrap().len();
    assert!(
        invoke("same", false, false, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("http.followRedirects")
    );
    assert_eq!(requests.lock().unwrap().len(), before + 1);
    let bodies = disposed.lock().unwrap().clone();
    assert!(bodies.len() >= 4);
    for body in bodies {
        tokio::time::timeout(Duration::from_secs(5), body.cancelled()).await?;
    }
    let oplog = harness
        .executor
        .get_oplog(&harness.worker_id, OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().all(|entry| !matches!(&entry.entry, PublicOplogEntry::Start(params) if params.function_name.starts_with("sockets::"))));
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn clock_races_complete_through_tool_entity_without_suspending_owner(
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

    let agent = agent_key!("ToolStreamingCaller", "clock-race-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let boundary = executor.oplog_max_index(&worker).await?;
    let result = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "clock_races_through_tool_entity",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, ["2", "2", "timer", "flag", "settled"]);

    let interval = executor.get_oplog(&worker, boundary).await?;
    assert!(
        interval
            .iter()
            .filter(|entry| entry.oplog_index > boundary)
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "tool/entity clock-race interval unexpectedly contained a Suspend entry"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn tool_bodies_read_pending_card_events_without_scanning_the_invocation_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const LOCAL_READS: u32 = 500;
    const TOOL_CALLS: u32 = 15;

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

    let agent = agent_key!("ToolStreamingCaller", "card-boundary-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let boundary = executor.oplog_max_index(&worker).await?;
    let entries_read_before = executor.oplog_entries_read(&worker.agent_id);
    let completed = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "local_clocks_then_tool_clocks",
            data_value!(LOCAL_READS, TOOL_CALLS),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(completed, TOOL_CALLS);
    let entries_read = executor.oplog_entries_read(&worker.agent_id) - entries_read_before;

    let interval = executor.get_oplog(&worker, boundary).await?;
    let tool_bodies = interval
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke"
            )
        })
        .count();
    assert_eq!(tool_bodies, TOOL_CALLS as usize);
    let invocation_entries = interval
        .iter()
        .filter(|entry| entry.oplog_index > boundary)
        .count() as u64;
    // Each tool body crosses the card event boundary in a new entity Store. Reading the
    // pending card events must not depend on how many entries the invocation appended before.
    assert!(
        entries_read < invocation_entries,
        "tool bodies read {entries_read} oplog entries during an invocation of \
         {invocation_entries} entries"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn long_clock_through_tool_entity_suspends_and_reconstructs_owner(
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

    let agent = agent_key!("ToolStreamingCaller", "long-clock-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let loads = executor.instance_load_count(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "long_clock_through_tool_entity",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("tool timer finished before suspension: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(15), async {
            executor.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10)).await?;
            while executor.worker_is_loaded(&worker.clone()).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let result = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, ["20", "settled"]);
    assert!(executor.instance_load_count(&worker.agent_id) > loads);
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
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn aggregate_clocks_through_tool_entities_suspend_after_short_result(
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
    let agent = agent_key!("ToolStreamingCaller", "aggregate-clock-tool-owner");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let loads = executor.instance_load_count(&worker.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "aggregate_clocks_through_tool_entities",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("aggregate finished before suspension: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(15), async {
            executor.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10)).await?;
            while executor.worker_is_loaded(&worker.clone()).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let parked = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let entity_starts: Vec<_> = parked
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(entity_starts.len(), 2);
    assert_eq!(
        parked
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::End(params) if entity_starts.contains(&params.start_index)
            ))
            .count(),
        1,
        "the short producer must finish before the remaining aggregate wait unloads"
    );
    let result = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<Vec<String>>()?;
    assert_eq!(result, ["20", "2", "settled"]);
    assert!(executor.instance_load_count(&worker.agent_id) > loads);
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
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn builtin_web_fetch_has_expected_behavior_and_replays_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("web_fetch")] web_fetch: &PrecompiledComponent,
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
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, web_fetch)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", web_fetch.wasm_name)),
        false,
        true,
    )
    .await?;
    let definition = metadata
        .tools
        .iter()
        .find(|definition| definition.name() == Some("web-fetch"))
        .cloned()
        .expect("web-fetch metadata is present");
    assert!(!definition.requires_filesystem);
    for command in &definition.commands.nodes {
        if let Some(body) = &command.body {
            assert!(
                body.annotations
                    .as_ref()
                    .expect("web-fetch command body has annotations")
                    .open_world
            );
        }
    }
    let command_index = definition
        .command_index_by_path(&[])
        .expect("web-fetch root command is present");
    let command_body = definition.commands.nodes[command_index]
        .body
        .as_ref()
        .expect("web-fetch root command has a body");
    let conversion_option = command_body
        .options
        .iter()
        .find(|option| option.long == "convert-html-to-text")
        .expect("web-fetch exports the convert-html-to-text option");
    assert!(!conversion_option.required);
    assert!(matches!(
        conversion_option.shape,
        OptionShape::Scalar(SchemaType::Bool { .. })
    ));
    let input_schema = definition.canonical_input_record_schema(command_index)?;
    let SchemaType::Record { fields, .. } = &input_schema.root else {
        anyhow::bail!("web-fetch canonical input is not a record")
    };
    let conversion_field = fields
        .iter()
        .find(|field| field.name == "convert-html-to-text")
        .expect("web-fetch canonical input contains convert-html-to-text");
    assert_eq!(
        conversion_field.body,
        SchemaType::option(SchemaType::bool())
    );
    let deployment = ToolDeployment::new(context.account_id, &provider_component)
        .tools(metadata.tools)
        .bound_to("ToolStreamingCaller")
        .build();
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );

    let agent_id = agent_key!("ToolStreamingCaller", "web-fetch");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let caller = callers::account(context.account_id);
    let WebFetchHttpServers {
        source_port,
        target_port,
        source_server,
        source_requests,
        target_requests,
        target_server,
        bounded_body_gate,
        timeout_started,
        timeout_cancelled,
        interrupted_started,
        interrupted_requests,
    } = start_web_fetch_http_servers().await;
    let source_url = |path: &str| format!("http://127.0.0.1:{source_port}{path}");

    let html = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/html"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(html.0, source_url("/html"));
    assert_eq!(html.1, 200);
    assert_eq!(html.2.as_deref(), Some("text/html; charset=utf-8"));
    assert_eq!(
        html.3,
        "<html><body><h1>Fetch title</h1><script>hidden()</script><p>Readable body.</p></body></html>"
    );
    assert!(!html.4);

    let converted_html = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/html"), None, None, None, Some(true)),
        )
        .await?,
    )?;
    assert!(
        converted_html.3.contains("Fetch title"),
        "{}",
        converted_html.3
    );
    assert!(
        converted_html.3.contains("Readable body."),
        "{}",
        converted_html.3
    );
    assert!(!converted_html.3.contains("hidden"), "{}", converted_html.3);
    assert!(!converted_html.3.contains("<h1>"), "{}", converted_html.3);
    assert!(!converted_html.3.contains("<p>"), "{}", converted_html.3);
    assert!(!converted_html.4);

    let missing = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/missing"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(missing.1, 404);
    assert_eq!(missing.3, "missing body");

    let relative = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/relative"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(relative.0, source_url("/relative-final"));
    assert_eq!(relative.3, "relative target");

    let cross_host = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/cross-host"), None, None, None, None),
        )
        .await?,
    )?;
    assert_eq!(
        cross_host.0,
        format!("http://127.0.0.1:{target_port}/cross-host-final")
    );
    assert_eq!(cross_host.3, "cross-host target");
    assert_eq!(target_requests.load(Ordering::SeqCst), 1);

    let streaming = expect_web_fetch_success(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            invoke_web_fetch(
                &executor,
                &worker_id.agent_id,
                fingerprint,
                caller.clone(),
                &definition,
                IdempotencyKey::fresh(),
                web_fetch_input(source_url("/streaming"), None, Some(5), None, None),
            ),
        )
        .await
        .expect("bounded fetch must return before the server finishes the body")?,
    )?;
    bounded_body_gate.notify_waiters();
    assert_eq!(streaming.3, "abcde");
    assert!(streaming.4);

    for (path, expected) in [
        ("/invalid-utf8", "invalid-text-encoding"),
        ("/binary", "unsupported-content-type"),
        ("/cycle", "unsafe-redirect"),
    ] {
        let result = invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url(path), None, None, None, None),
        )
        .await?;
        assert_tool_error(result, expected, "web-fetch")?;
    }

    let no_redirects = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        IdempotencyKey::fresh(),
        web_fetch_input(source_url("/relative"), None, None, Some(0), None),
    )
    .await?;
    assert_tool_error(no_redirects, "redirect-limit", "web-fetch")?;

    let invalid_limit = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        IdempotencyKey::fresh(),
        web_fetch_input(
            source_url("/html"),
            None,
            Some(5 * 1024 * 1024 + 1),
            None,
            None,
        ),
    )
    .await?;
    assert_tool_error(invalid_limit, "invalid-safety-limit", "web-fetch")?;

    let timed_out = {
        let timed_out = invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            IdempotencyKey::fresh(),
            web_fetch_input(source_url("/slow-stream"), Some(500), None, None, None),
        );
        let (started, result) = tokio::join!(
            tokio::time::timeout(std::time::Duration::from_secs(2), timeout_started),
            tokio::time::timeout(std::time::Duration::from_secs(2), timed_out),
        );
        started
            .expect("slow response body did not start")
            .map_err(|_| anyhow::anyhow!("slow response producer stopped before starting"))?;
        result.expect("web-fetch total deadline did not stop an active response stream")?
    };
    assert_tool_error(timed_out, "timeout", "web-fetch")?;
    tokio::time::timeout(std::time::Duration::from_secs(2), timeout_cancelled)
        .await
        .expect("timed-out web-fetch did not cancel the response body")
        .map_err(|_| anyhow::anyhow!("slow response producer stopped without cancellation"))?;

    let header_timeout = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        IdempotencyKey::fresh(),
        web_fetch_input(source_url("/slow-headers"), Some(300), None, None, None),
    )
    .await?;
    assert_tool_error(header_timeout, "timeout", "web-fetch")?;

    let replay_key = IdempotencyKey::fresh();
    let replay_input = web_fetch_input(source_url("/cross-host"), None, None, None, None);
    let first = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            replay_key.clone(),
            replay_input.clone(),
        )
        .await?,
    )?;
    let target_requests_before_restart = target_requests.load(Ordering::SeqCst);
    assert_eq!(target_requests_before_restart, 2);

    let interrupted_key = IdempotencyKey::fresh();
    let interrupted_input =
        web_fetch_input(source_url("/interrupted"), Some(10_000), None, None, None);
    let interrupted = invoke_web_fetch(
        &executor,
        &worker_id.agent_id,
        fingerprint,
        caller.clone(),
        &definition,
        interrupted_key.clone(),
        interrupted_input.clone(),
    );
    tokio::pin!(interrupted);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::select! {
            started = interrupted_started => started
                .map_err(|_| anyhow::anyhow!("interrupted response producer stopped before starting")),
            result = &mut interrupted => anyhow::bail!(
                "web-fetch completed before the worker interruption: {result:?}"
            ),
        }
    })
    .await
    .expect("interrupted response body did not start")?;
    assert_eq!(interrupted_requests.load(Ordering::SeqCst), 1);
    let source_requests_before_restart = source_requests.load(Ordering::SeqCst);

    executor.simulated_crash(&worker_id).await?;
    let interrupted_result = expect_web_fetch_success(
        tokio::time::timeout(std::time::Duration::from_secs(10), &mut interrupted)
            .await
            .expect("interrupted web-fetch did not recover after the simulated crash")?,
    )?;
    assert_eq!(interrupted_result.3, "retried after interruption");
    assert_eq!(
        interrupted_requests.load(Ordering::SeqCst),
        2,
        "an interrupted incomplete fetch must retry its GET during recovery"
    );
    assert_eq!(
        source_requests.load(Ordering::SeqCst),
        source_requests_before_restart + 1,
        "component reconstruction must replay completed source requests without repeating HTTP"
    );
    assert_eq!(
        target_requests.load(Ordering::SeqCst),
        target_requests_before_restart,
        "component reconstruction must replay completed redirected requests without repeating HTTP"
    );
    let replayed_interrupted = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller.clone(),
            &definition,
            interrupted_key,
            interrupted_input,
        )
        .await?,
    )?;
    assert_eq!(replayed_interrupted, interrupted_result);

    let replayed = expect_web_fetch_success(
        invoke_web_fetch(
            &executor,
            &worker_id.agent_id,
            fingerprint,
            caller,
            &definition,
            replay_key,
            replay_input,
        )
        .await?,
    )?;
    assert_eq!(replayed, first);
    assert_eq!(
        target_requests.load(Ordering::SeqCst),
        target_requests_before_restart,
        "completed fetch must replay after worker restart without repeating HTTP"
    );
    assert_eq!(
        interrupted_requests.load(Ordering::SeqCst),
        2,
        "retrying a recovered incomplete fetch must not repeat its GET"
    );
    assert_eq!(
        source_requests.load(Ordering::SeqCst),
        source_requests_before_restart + 1,
        "retrying recovered and completed fetches must not repeat HTTP"
    );

    executor.shutdown_and_wait_for_invocation_loops().await?;
    source_server.abort();
    target_server.abort();
    Ok(())
}

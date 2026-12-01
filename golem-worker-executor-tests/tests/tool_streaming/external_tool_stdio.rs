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

//! The stdin and stdout of external tool calls: cancel, end and terminal closes, their
//! replay after a restart, and native tools that read the stdin of a client call.

use super::*;
use test_r::{test, timeout};

/// How the client closes the stdin of an external tool call.
#[derive(Clone)]
enum StdinClose {
    Cancel,
    End,
    Terminal(StreamTerminal),
}

/// What `streaming run` writes to stdout first in the modes that these tests use.
const RUN_MARKER: &[u8] = b"marker:";

/// An external tool call whose body runs: its marker arrived on stdout, and the client holds
/// its stdin open.
struct RunningExternalToolCall {
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    worker_id: golem_common::model::OwnedAgentId,
    sender: tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    responses: tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    accepted: golem_api_grpc::proto::golem::worker::InvocationAccepted,
    stdout: Vec<u8>,
}

/// An external tool call that ended with a success, with what a test needs to go on with its
/// agent.
struct EndedExternalToolCall {
    stdout_after_marker: String,
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    worker_id: golem_common::model::OwnedAgentId,
}

/// Starts `streaming run` in `mode` from outside the agent, with stdin and stdout attached.
async fn start_external_streaming_run(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &golem_common::model::AgentId,
    mode: &str,
) -> anyhow::Result<(
    tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    golem_api_grpc::proto::golem::worker::InvocationAccepted,
)> {
    start_external_run_of(executor, context, worker_id, "streaming", mode).await
}

/// Starts the command `run` of the tool `tool` in `mode` from outside the agent, with stdin and
/// stdout attached.
async fn start_external_run_of(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &golem_common::model::AgentId,
    tool: &str,
    mode: &str,
) -> anyhow::Result<(
    tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    golem_api_grpc::proto::golem::worker::InvocationAccepted,
)> {
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "mode".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String(mode.to_string())],
        },
    );
    start_external_tool_command(executor, context, worker_id, tool, "run", input).await
}

async fn start_external_tool_command(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &golem_common::model::AgentId,
    tool: &str,
    command: &str,
    input: TypedSchemaValue,
) -> anyhow::Result<(
    tokio::sync::mpsc::Sender<golem_api_grpc::proto::golem::worker::InvocationRequest>,
    tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    golem_api_grpc::proto::golem::worker::InvocationAccepted,
)> {
    use golem_api_grpc::proto::golem::worker::{
        ExternalToolInvocation, InvocationRequest, InvocationStart, invocation_request,
        invocation_response,
    };
    let metadata = executor
        .get_worker_metadata(&OwnedAgentId::new(
            executor.context.default_environment_id,
            worker_id,
        ))
        .await?;
    let key = IdempotencyKey::fresh();
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                target: Some(id_target(&OwnedAgentId::new(
                    context.default_environment_id,
                    worker_id,
                ))),
                idempotency_key: Some(key.clone().into()),
                auth_ctx: Some(executor.auth_ctx().into()),
                caller: Some(callers::account(context.account_id).into()),
                environment_id: Some(context.default_environment_id.into()),
                component_owner_account_id: Some(context.account_id.into()),
                expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                external_tool: Some(ExternalToolInvocation {
                    tool_name: tool.to_string(),
                    command_path: vec![command.to_string()],
                    input: Some(input.try_into().map_err(anyhow::Error::msg)?),
                    stdin: true,
                    stdout: true,
                    stderr: false,
                    fresh_owner: false,
                    expected_deployment_revision: None,
                }),
                request_key: Some(
                    golem_common::model::InvocationRequestKey::external(
                        executor.auth_ctx().idempotency_scope(),
                        Some(&key),
                    )
                    .into(),
                ),
                ..Default::default()
            })),
        })
        .await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let acceptance = responses.message().await?.expect("session acceptance");
    let Some(invocation_response::Response::Accepted(accepted)) = acceptance.response else {
        anyhow::bail!("the session was not accepted: {acceptance:?}");
    };
    Ok((sender, responses, accepted))
}

async fn local_stream_id_of_external_role(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    role: golem_api_grpc::proto::golem::worker::ToolByteStreamRole,
) -> anyhow::Result<golem_common::model::durable_stream::LocalStreamId> {
    use golem_common::model::durable_stream::{LocalStreamId, StreamId};
    use golem_worker_executor::durable_host::durable_session::durable_stream_mapping_from_proto;

    let mapping = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(role as i32))
        .expect("accepted tool stream role");
    let handle = durable_stream_mapping_from_proto(mapping.clone())
        .map_err(anyhow::Error::msg)?
        .handle;
    assert_eq!(&handle.producer, worker_id);
    let mut matching = Vec::new();
    for entry in executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            OplogIndex::INITIAL,
        )
        .await?
    {
        if matches!(entry.entry, PublicOplogEntry::StreamRegistered(_))
            && StreamId::derive(
                handle.producer_environment_id,
                &handle.producer,
                handle.expected_producer_fingerprint,
                entry.oplog_index,
            ) == handle.stream_id
        {
            matching.push(LocalStreamId(entry.oplog_index));
        }
    }
    assert_eq!(
        matching.len(),
        1,
        "the accepted role must identify one local registration"
    );
    Ok(matching[0])
}

/// The request with which the client closes the stdin of an accepted external tool call.
fn stdin_close_request(
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    close: StdinClose,
) -> golem_api_grpc::proto::golem::worker::InvocationRequest {
    use golem_api_grpc::proto::golem::worker::{
        InvocationRequest, StreamDirection, StreamEnd, StreamTerminalAuthor as ProtoTerminalAuthor,
        ToolByteStreamRole, invocation_request,
    };
    let stdin = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("stdin role");
    let transport_stream_id = stdin.transport_stream_id;
    let durable_stream_id = stdin.handle.as_ref().unwrap().stream_id;
    let terminal = match close {
        StdinClose::Cancel => StreamTerminal::Failed(StreamError::Interrupted(
            "stream producer cancelled".to_string(),
        )),
        StdinClose::End => StreamTerminal::Finished,
        StdinClose::Terminal(terminal) => terminal,
    };
    InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id,
            producer_sequence: 0,
            direction: StreamDirection::Input as i32,
            authored_by: ProtoTerminalAuthor::Guest as i32,
            outcome: Some(terminal.try_into().expect("stdin terminal")),
            durable_stream_id,
            epoch: accepted.epoch,
            durable_offset: Vec::new(),
        })),
    }
}

/// Reads the responses of an external tool call to their end and returns the rest of its
/// stdout. Fails unless the tool returned a success and the session finished with a success.
/// `awaited` names the end of the call in the error of the time limit.
async fn stdout_of_a_successful_run(
    responses: &mut tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    awaited: &str,
) -> anyhow::Result<Vec<u8>> {
    stdout_of_a_successful_run_with_terminal(responses, awaited, None).await
}

async fn stdout_of_a_successful_run_with_terminal(
    responses: &mut tonic::Streaming<golem_api_grpc::proto::golem::worker::InvocationResponse>,
    awaited: &str,
    expected_terminal: Option<(u64, StreamTerminal)>,
) -> anyhow::Result<Vec<u8>> {
    use golem_api_grpc::proto::golem::worker::{
        StreamDirection, StreamTerminalAuthor, invocation_response, invocation_session_completion,
        invocation_session_result,
    };
    use golem_common::model::oplog::PublicExternalToolResult;
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut stdout = Vec::new();
        let mut succeeded = false;
        let mut finished = false;
        let mut terminal_seen = false;
        while let Some(response) = responses.message().await? {
            match response.response {
                Some(invocation_response::Response::OutputItem(item)) => {
                    if let Some((stream_id, _)) = &expected_terminal {
                        assert_eq!(item.transport_stream_id, *stream_id);
                        assert!(!terminal_seen, "stdout bytes followed its terminal");
                    }
                    stdout.extend(item.packed_u8);
                }
                Some(invocation_response::Response::StreamEnd(end))
                    if end.direction == StreamDirection::Output as i32 =>
                {
                    if let Some((stream_id, terminal)) = &expected_terminal {
                        assert_eq!(end.transport_stream_id, *stream_id);
                        assert!(!terminal_seen, "stdout has more than one terminal");
                        assert_eq!(end.authored_by, StreamTerminalAuthor::Host as i32);
                        assert_eq!(end.direction, StreamDirection::Output as i32);
                        assert_eq!(
                            end.producer_sequence,
                            RUN_MARKER.len() as u64 + stdout.len() as u64
                        );
                        assert_eq!(
                            StreamTerminal::try_from(end.outcome.expect("stdout terminal"))
                                .map_err(anyhow::Error::msg)?,
                            *terminal,
                        );
                        terminal_seen = true;
                    }
                }
                Some(invocation_response::Response::Result(result)) => {
                    let Some(invocation_session_result::Result::ToolResult(result)) = result.result
                    else {
                        anyhow::bail!("the session returned a non-tool result");
                    };
                    let result: PublicExternalToolResult =
                        result.try_into().map_err(anyhow::Error::msg)?;
                    anyhow::ensure!(
                        matches!(result, PublicExternalToolResult::Success(_)),
                        "the tool call failed: {result:?}"
                    );
                    succeeded = true;
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    anyhow::ensure!(
                        matches!(
                            completion.outcome,
                            Some(invocation_session_completion::Outcome::Success(_))
                        ),
                        "the session failed: {completion:?}"
                    );
                    finished = true;
                }
                _ => {}
            }
        }
        anyhow::ensure!(succeeded, "the session ended without a tool result");
        anyhow::ensure!(finished, "the session ended without its completion");
        anyhow::ensure!(
            expected_terminal.is_none() || terminal_seen,
            "the session ended without the typed stdout terminal"
        );
        Ok(stdout)
    })
    .await
    .map_err(|_| anyhow::anyhow!("waited 60 s for {awaited}"))?
}

/// Starts an executor and a new agent that has the `streaming` tool.
async fn start_an_agent_with_the_streaming_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    name: &str,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<(
    TestContext,
    Arc<TestEnvironmentStateService>,
    TestWorkerExecutor,
    golem_common::model::OwnedAgentId,
)> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            ..overrides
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
    let mut deployment =
        rust_provider_deployment(context.account_id, &provider_component, metadata.tools)
            .bound_to("ToolStreamingCaller")
            .build();
    // The tool may use the files of the agent, as bash may. Only a call from outside gives such
    // a tool a live stdin: an agent's call hands the stdin over when it has ended.
    for bindings in deployment.tool_bindings.values_mut() {
        bindings
            .get_mut(&ToolName::try_from("streaming").unwrap())
            .unwrap()
            .filesystem_access = ToolFilesystemAccess::Allowed;
    }
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let worker_id = executor
        .start_agent(
            &caller_component.id,
            agent_key!("ToolStreamingCaller", name),
        )
        .await?;
    Ok((context, environment_state, executor, worker_id))
}

/// Starts `streaming run` in `mode` from outside a new agent and waits for the marker on
/// stdout: the tool body runs, and the client holds its stdin open.
async fn start_an_external_tool_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    mode: &str,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<RunningExternalToolCall> {
    use golem_api_grpc::proto::golem::worker::invocation_response;
    let (context, environment_state, executor, worker_id) = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        &format!("external-{mode}"),
        overrides,
    )
    .await?;
    let (sender, mut responses, accepted) =
        start_external_streaming_run(&executor, &context, &worker_id.agent_id, mode).await?;
    let mut stdout = Vec::new();
    tokio::time::timeout(Duration::from_secs(60), async {
        while stdout.len() < RUN_MARKER.len() {
            match responses.message().await?.map(|response| response.response) {
                Some(Some(invocation_response::Response::OutputItem(item))) => {
                    stdout.extend(item.packed_u8);
                }
                other => anyhow::bail!("expected the marker on stdout, got {other:?}"),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("waited 60 s for the marker on stdout"))??;
    anyhow::ensure!(
        stdout == RUN_MARKER,
        "expected the marker on stdout, got {stdout:?}"
    );
    Ok(RunningExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        sender,
        responses,
        accepted,
        stdout,
    })
}

/// The client closes the stdin of a running external tool call, and the call must end with a
/// success. What the tool wrote to stdout after the marker says how its stdin ended.
async fn close_the_stdin_of_an_external_tool_call(
    call: RunningExternalToolCall,
    close: StdinClose,
) -> anyhow::Result<EndedExternalToolCall> {
    let RunningExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        sender,
        mut responses,
        accepted,
        mut stdout,
    } = call;
    sender.send(stdin_close_request(&accepted, close)).await?;
    stdout.extend(
        stdout_of_a_successful_run(
            &mut responses,
            "the end of the call after its stdin was closed",
        )
        .await?,
    );
    Ok(EndedExternalToolCall {
        stdout_after_marker: String::from_utf8_lossy(&stdout[RUN_MARKER.len()..]).into_owned(),
        context,
        environment_state,
        executor,
        worker_id,
    })
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn stdin_cancel_reaches_a_tool_that_computes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-spin",
        Default::default(),
    )
    .await?;
    // The body computes for a while before the client cancels.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::Cancel).await?;
    assert_eq!(
        ended.stdout_after_marker,
        "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn stdin_cancel_reaches_a_tool_that_waits_on_a_long_clock(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-clock",
        TestExecutorOverrides {
            // The interval of `long_clock_through_tool_entity_suspends_and_reconstructs_owner`,
            // where the owner of a tool that waits on a clock is suspended.
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    // A client's open stdin keeps the owner in memory, so the cancel reaches a tool that was
    // never unloaded.
    let owned = OwnedAgentId::new(
        call.context.default_environment_id,
        &call.worker_id.agent_id,
    );
    let loads = call.executor.instance_load_count(&call.worker_id.agent_id);
    let held_open = std::time::Instant::now();
    while held_open.elapsed() < Duration::from_secs(3) {
        assert!(
            call.executor.worker_is_loaded(&owned).await,
            "the owner was unloaded while a client held the stdin of its tool call open"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        call.executor
            .get_oplog(&owned, OplogIndex::INITIAL)
            .await?
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "the owner was suspended while a client held the stdin of its tool call open"
    );
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::Cancel).await?;
    assert_eq!(
        ended.stdout_after_marker,
        "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")"
    );
    assert_eq!(
        ended
            .executor
            .instance_load_count(&ended.worker_id.agent_id),
        loads
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_clean_end_of_stdin_stays_a_clean_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-spin",
        Default::default(),
    )
    .await?;
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::End).await?;
    assert_eq!(ended.stdout_after_marker, "stdin-eof");
    Ok(())
}

/// Covers a tool body that makes no other host call while it reads its stdin.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_cancelled_stdin_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::ToolByteStreamRole;
    use golem_common::model::durable_stream::{
        StreamTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
    };
    use golem_schema::schema::IntoTypedSchemaValue;

    let typed_failure = (917u64, "producer rejected".to_string()).into_typed_schema_value()?;
    let typed_message = format!("{typed_failure:?}");
    for (terminal, expected_stdout) in [
        (
            StreamTerminal::Failed(StreamError::Cancelled),
            "stdin-cancelled".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::Abandoned),
            "stdin-failed:ByteStreamFailure::Abandoned".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::ResourceExhausted("input limit".into())),
            "stdin-failed:ByteStreamFailure::ResourceExhausted".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::Trapped("producer trapped".into())),
            "stdin-failed:ByteStreamFailure::Failed(\"producer trapped\")".to_string(),
        ),
        (
            StreamTerminal::Failed(StreamError::Failed(Box::new(typed_failure))),
            format!("stdin-failed:ByteStreamFailure::Failed({typed_message:?})"),
        ),
        (
            StreamTerminal::Failed(StreamError::Interrupted("stream producer cancelled".into())),
            "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")".to_string(),
        ),
        (StreamTerminal::Finished, "stdin-eof".to_string()),
    ] {
        let call = start_an_external_tool_call(
            last_unique_id,
            deps,
            provider,
            caller,
            "stdin-or-spin",
            Default::default(),
        )
        .await?;
        let stdin_id = local_stream_id_of_external_role(
            &call.executor,
            &call.worker_id.agent_id,
            &call.accepted,
            ToolByteStreamRole::Stdin,
        )
        .await?;
        let ended =
            close_the_stdin_of_an_external_tool_call(call, StdinClose::Terminal(terminal.clone()))
                .await?;
        assert_eq!(ended.stdout_after_marker, expected_stdout, "{terminal:?}");
        let mut matching = Vec::new();
        for entry in ended
            .executor
            .get_oplog(&ended.worker_id, OplogIndex::INITIAL)
            .await?
        {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                if record.stream_id == stdin_id {
                    matching.push(record);
                }
            }
        }
        assert_eq!(
            matching.len(),
            1,
            "the original stdin terminal: {terminal:?}"
        );
        assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Guest);
        assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
        assert_eq!(matching[0].sequence, 0);
        assert_eq!(matching[0].terminal, terminal);
        the_agent_answers_after_a_restart(deps, ended, Default::default()).await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn external_tool_stdout_failures_are_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::ToolByteStreamRole;
    use golem_common::model::durable_stream::{
        StreamTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
    };

    for (mode, error) in [
        (
            "explicit-stdout-cancelled",
            StreamError::Interrupted("tool output cancelled".into()),
        ),
        ("explicit-stdout-abandoned", StreamError::Abandoned),
        (
            "explicit-stdout-resource-exhausted",
            StreamError::ResourceExhausted("tool output attachment limit".into()),
        ),
        (
            "explicit-stdout-failure",
            StreamError::Interrupted("stream producer failed".into()),
        ),
    ] {
        let call = start_an_external_tool_call(
            last_unique_id,
            deps,
            provider,
            caller,
            mode,
            Default::default(),
        )
        .await?;
        let durable_stdout_id = local_stream_id_of_external_role(
            &call.executor,
            &call.worker_id.agent_id,
            &call.accepted,
            ToolByteStreamRole::Stdout,
        )
        .await?;
        let RunningExternalToolCall {
            context,
            environment_state,
            executor,
            worker_id,
            sender,
            mut responses,
            accepted,
            mut stdout,
        } = call;
        let stdout_id = accepted
            .stream_mappings
            .iter()
            .find(|mapping| {
                mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdout as i32)
            })
            .expect("stdout role")
            .transport_stream_id;
        let terminal = StreamTerminal::Failed(error);
        stdout.extend(
            stdout_of_a_successful_run_with_terminal(
                &mut responses,
                mode,
                Some((stdout_id, terminal.clone())),
            )
            .await?,
        );
        assert_eq!(stdout, RUN_MARKER, "{mode}");
        let mut matching = Vec::new();
        for entry in executor.get_oplog(&worker_id, OplogIndex::INITIAL).await? {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                if record.stream_id == durable_stdout_id {
                    matching.push(record);
                }
            }
        }
        assert_eq!(matching.len(), 1, "the original stdout terminal: {mode}");
        assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Host);
        assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
        assert_eq!(matching[0].sequence, RUN_MARKER.len() as u64);
        assert_eq!(matching[0].terminal, terminal);
        drop(sender);
        drop(responses);
        the_agent_answers_after_a_restart(
            deps,
            EndedExternalToolCall {
                stdout_after_marker: String::new(),
                context,
                environment_state,
                executor,
                worker_id,
            },
            Default::default(),
        )
        .await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn external_tool_stdout_attachment_limit_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::{
        StreamDirection, StreamTerminalAuthor as ProtoTerminalAuthor, ToolByteStreamRole,
        invocation_response, invocation_session_completion, invocation_session_result,
    };
    use golem_common::model::durable_stream::{
        StreamTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
    };
    use golem_common::model::oplog::PublicExternalToolResult;

    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_tool_attachment_bytes = 64;
            config.retry.max_attempts = 0;
        })),
        ..Default::default()
    };
    let (context, environment_state, executor, worker_id) = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        "external-stdout-attachment-limit",
        overrides.clone(),
    )
    .await?;
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            golem_common::schema::NamedFieldType {
                name: "path".to_string(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String(
                "stdout-over:/external-stdout-limit.bin".to_string(),
            )],
        },
    );
    let (sender, mut responses, accepted) = start_external_tool_command(
        &executor,
        &context,
        &worker_id.agent_id,
        "capable-streaming",
        "run-capable",
        input,
    )
    .await?;
    let durable_stdout_id = local_stream_id_of_external_role(
        &executor,
        &worker_id.agent_id,
        &accepted,
        ToolByteStreamRole::Stdout,
    )
    .await?;
    let stdout_id = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdout as i32))
        .expect("stdout role")
        .transport_stream_id;
    sender
        .send(stdin_close_request(&accepted, StdinClose::End))
        .await?;
    let terminal = StreamTerminal::Failed(StreamError::ResourceExhausted(
        "tool output attachment limit".into(),
    ));
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut terminal_seen = false;
        let mut result_seen = false;
        let mut finished = false;
        while let Some(response) = responses.message().await? {
            match response.response {
                Some(invocation_response::Response::OutputItem(item)) => {
                    anyhow::bail!("the rejected stdout write published bytes: {item:?}");
                }
                Some(invocation_response::Response::StreamEnd(end)) => {
                    assert!(!terminal_seen, "stdout must end once");
                    assert_eq!(end.transport_stream_id, stdout_id);
                    assert_eq!(end.authored_by, ProtoTerminalAuthor::Host as i32);
                    assert_eq!(end.direction, StreamDirection::Output as i32);
                    assert_eq!(end.producer_sequence, 0);
                    assert_eq!(
                        StreamTerminal::try_from(end.outcome.expect("stdout terminal"))
                            .map_err(anyhow::Error::msg)?,
                        terminal,
                    );
                    terminal_seen = true;
                }
                Some(invocation_response::Response::Result(result)) => {
                    let Some(invocation_session_result::Result::ToolResult(result)) = result.result
                    else {
                        anyhow::bail!("expected the tool result");
                    };
                    let result: PublicExternalToolResult =
                        result.try_into().map_err(anyhow::Error::msg)?;
                    assert_eq!(
                        result,
                        PublicExternalToolResult::Failure(
                            SerializableToolRpcError::ResourceExhausted(
                                "tool stdout exceeded the attachment byte limit".into(),
                            )
                        ),
                    );
                    result_seen = true;
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    assert!(
                        matches!(
                            completion.outcome,
                            Some(invocation_session_completion::Outcome::Success(_))
                        ),
                        "the tool's quota failure must remain a structured result: {completion:?}"
                    );
                    finished = true;
                }
                _ => {}
            }
        }
        assert!(terminal_seen && result_seen && finished);
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let mut matching = Vec::new();
    for entry in &oplog {
        if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
            let record = StreamTerminalRecord::from_value(params.record.value())
                .map_err(anyhow::Error::msg)?;
            if record.stream_id == durable_stdout_id {
                matching.push(record);
            }
        }
    }
    assert_eq!(
        matching.len(),
        1,
        "the original host-selected stdout terminal"
    );
    assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Host);
    assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
    assert_eq!(matching[0].sequence, 0);
    assert_eq!(matching[0].terminal, terminal);
    drop(sender);
    drop(responses);
    the_agent_answers_after_a_restart(
        deps,
        EndedExternalToolCall {
            stdout_after_marker: String::new(),
            context,
            environment_state,
            executor,
            worker_id,
        },
        overrides,
    )
    .await
}

/// Covers a tool body whose stdin is cancelled while it waits on a clock, with no earlier host
/// call of the body that ended: the wait is dropped at the same place in both runs.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_stdin_cancelled_during_a_single_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-clock",
        Default::default(),
    )
    .await?;
    let cancelled = close_the_stdin_of_an_external_tool_call(call, StdinClose::Cancel).await?;
    assert_eq!(
        cancelled.stdout_after_marker,
        "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")"
    );
    the_agent_answers_after_a_restart(deps, cancelled, Default::default()).await
}

/// Covers a tool body that made host calls while it read its stdin, and read the end of its
/// stdin after some of them ended: a wait that ended, a write, and a wait that was still
/// pending, as a script `sleep 0.5; echo first; sleep 300` stopped with Ctrl+C makes. The body
/// read the end of its stdin after the first wait and the write; its replay must give it the
/// end there, not before the first wait ends. A replay that gives it earlier makes the body
/// drop a wait that ended and never start the pending one, and the agent never answers again.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_stdin_cancelled_after_a_completed_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_stdin_closed_after_a_completed_wait_is_replayed_after_a_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        StdinClose::Cancel,
        "first;stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")",
    )
    .await
}

/// As [`a_stdin_cancelled_after_a_completed_wait_is_replayed_after_a_restart`], with a stdin
/// that ends cleanly instead of being cancelled.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_stdin_ended_after_a_completed_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_stdin_closed_after_a_completed_wait_is_replayed_after_a_restart(
        last_unique_id,
        deps,
        provider,
        caller,
        StdinClose::End,
        "first;stdin-eof",
    )
    .await
}

async fn a_stdin_closed_after_a_completed_wait_is_replayed_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    close: StdinClose,
    expected_stdout_after_marker: &str,
) -> anyhow::Result<()> {
    let mut call = start_an_external_tool_call(
        last_unique_id,
        deps,
        provider,
        caller,
        "stdin-or-two-clocks",
        Default::default(),
    )
    .await?;
    // The first wait of the body ended and the body wrote `first;`: it is in its second wait
    // when the client closes the stdin.
    read_stdout_of_an_external_tool_call_until(&mut call, b"first;").await?;
    let closed = close_the_stdin_of_an_external_tool_call(call, close).await?;
    assert_eq!(closed.stdout_after_marker, expected_stdout_after_marker);
    the_agent_answers_after_a_restart(deps, closed, Default::default()).await
}

/// Reads the stdout of a running external tool call until what it wrote after the marker ends
/// with `expected`.
async fn read_stdout_of_an_external_tool_call_until(
    call: &mut RunningExternalToolCall,
    expected: &[u8],
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::invocation_response;
    tokio::time::timeout(Duration::from_secs(60), async {
        while !call.stdout[RUN_MARKER.len()..].ends_with(expected) {
            match call
                .responses
                .message()
                .await?
                .map(|response| response.response)
            {
                Some(Some(invocation_response::Response::OutputItem(item))) => {
                    call.stdout.extend(item.packed_u8);
                }
                other => anyhow::bail!(
                    "expected {} on stdout, got {other:?}",
                    String::from_utf8_lossy(expected)
                ),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "waited 60 s for {} on stdout",
            String::from_utf8_lossy(expected)
        )
    })?
}

/// Restarts the executor of an ended external tool call and calls the agent again. The new
/// executor has no agent in memory: the call loads the agent, and the load replays the ended
/// call from the journals. The replay must neither fail the agent nor leave the new call
/// without an answer.
async fn the_agent_answers_after_a_restart(
    deps: &WorkerExecutorTestDependencies,
    ended: EndedExternalToolCall,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::StreamTerminalRecord;

    let EndedExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        ..
    } = ended;
    let mut terminals_before_restart = Vec::new();
    for entry in executor.get_oplog(&worker_id, OplogIndex::INITIAL).await? {
        if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
            let record = StreamTerminalRecord::from_value(params.record.value())
                .map_err(anyhow::Error::msg)?;
            terminals_before_restart.push((entry.oplog_index, record));
        }
    }
    assert!(
        !terminals_before_restart.is_empty(),
        "the completed tool call must have committed stream terminals before reconstruction"
    );
    drop(executor);

    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state),
            ..overrides
        },
    )
    .await?;
    let (_stdin, mut responses, _) =
        start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
    let next_call =
        stdout_of_a_successful_run(&mut responses, "the end of the call after the restart").await;

    // A replay that failed shows in the agent before it shows in the next call.
    assert_ne!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed,
        "the agent failed after the restart"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_))),
        "the replay of the ended call must not fail"
    );
    next_call?;
    for (index, expected) in terminals_before_restart {
        let mut recovered = Vec::new();
        for entry in &oplog {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                if record.stream_id == expected.stream_id {
                    recovered.push((entry.oplog_index, record));
                }
            }
        }
        assert_eq!(
            recovered,
            vec![(index, expected)],
            "reconstruction must preserve each stream terminal without appending another one"
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_call_that_ends_with_its_stdin_open_leaves_the_agent_usable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (context, environment_state, executor, worker_id) = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        "open-stdin",
        Default::default(),
    )
    .await?;
    let loads = executor.instance_load_count(&worker_id.agent_id);
    // The tool returns without a read of its stdin, and the client never closes that stdin.
    for call in 1..=3 {
        let (_stdin, mut responses, _) =
            start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
        stdout_of_a_successful_run(
            &mut responses,
            &format!("the end of call {call} with an open stdin"),
        )
        .await?;
    }
    assert_eq!(
        executor.instance_load_count(&worker_id.agent_id),
        loads,
        "the agent was restarted between the calls"
    );
    drop(executor);

    // The next call loads the agent on a new executor, and the load replays the three calls.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state),
            ..Default::default()
        },
    )
    .await?;
    let (_stdin, mut responses, _) =
        start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
    let next_call =
        stdout_of_a_successful_run(&mut responses, "the end of the call after the restart").await;

    assert_ne!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed,
        "the agent failed after the restart"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_))),
        "a call that ended with its stdin open must not fail the agent"
    );
    next_call?;
    Ok(())
}

/// call, after `bytes_sent` earlier bytes.
fn stdin_item_request(
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    bytes_sent: u64,
    bytes: &[u8],
) -> golem_api_grpc::proto::golem::worker::InvocationRequest {
    use golem_api_grpc::proto::golem::worker::{
        InputStreamItem, InvocationRequest, ToolByteStreamRole, input_stream_item,
        invocation_request,
    };
    let stdin = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .expect("stdin role");
    InvocationRequest {
        request: Some(invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: stdin.transport_stream_id,
            sequence: bytes_sent,
            payload: Some(input_stream_item::Payload::PackedU8(bytes.to_vec())),
            durable_stream_id: stdin.handle.as_ref().unwrap().stream_id,
            epoch: accepted.epoch,
        })),
    }
}

/// [`stdin_close_request`] for a stdin that the client sent `bytes_sent` bytes to.
fn stdin_close_request_after(
    accepted: &golem_api_grpc::proto::golem::worker::InvocationAccepted,
    close: StdinClose,
    bytes_sent: u64,
) -> golem_api_grpc::proto::golem::worker::InvocationRequest {
    use golem_api_grpc::proto::golem::worker::invocation_request;
    let mut request = stdin_close_request(accepted, close);
    match &mut request.request {
        Some(invocation_request::Request::StreamEnd(end)) => {
            end.producer_sequence = bytes_sent;
        }
        _ => unreachable!("a stdin close is a cancel or an end"),
    }
    request
}

impl RunningExternalToolCall {
    /// Reads the call's stdout until it is `expected`. The body has then written all of it and
    /// still runs.
    async fn read_stdout_until_it_is(&mut self, expected: &str) -> anyhow::Result<()> {
        use golem_api_grpc::proto::golem::worker::invocation_response;
        tokio::time::timeout(Duration::from_secs(60), async {
            while self.stdout.len() < expected.len() {
                match self
                    .responses
                    .message()
                    .await?
                    .map(|response| response.response)
                {
                    Some(Some(invocation_response::Response::OutputItem(item))) => {
                        self.stdout.extend(item.packed_u8);
                    }
                    // The answer to what the client sent to the stdin.
                    Some(Some(invocation_response::Response::InputAck(_))) => {}
                    other => anyhow::bail!("expected {expected:?} on stdout, got {other:?}"),
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("waited 60 s for {expected:?} on stdout"))??;
        anyhow::ensure!(
            self.stdout == expected.as_bytes(),
            "expected {expected:?} on stdout, got {:?}",
            String::from_utf8_lossy(&self.stdout)
        );
        Ok(())
    }

    /// Reads the answers of the call until the session has taken the client's stdin up to the
    /// byte with the number `last`. What the call wrote to its stdout in between is kept.
    async fn wait_until_the_stdin_was_taken(&mut self, last: u64) -> anyhow::Result<()> {
        use golem_api_grpc::proto::golem::worker::invocation_response;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match self
                    .responses
                    .message()
                    .await?
                    .map(|response| response.response)
                {
                    Some(Some(invocation_response::Response::InputAck(ack)))
                        if ack.highest_contiguous_sequence == last =>
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    Some(Some(invocation_response::Response::OutputItem(item))) => {
                        self.stdout.extend(item.packed_u8);
                    }
                    Some(Some(
                        ended @ (invocation_response::Response::Finished(_)
                        | invocation_response::Response::Rejected(_)),
                    )) => anyhow::bail!(
                        "the call ended before it took the stdin of the client: {ended:?}"
                    ),
                    Some(_) => {}
                    None => {
                        anyhow::bail!("the session ended before it took the stdin of the client")
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("waited 30 s for the call to take the stdin of the client"))?
    }

    /// The client sends `bytes` to the stdin, after `bytes_sent` earlier bytes, and waits until
    /// the session has taken them.
    async fn send_to_the_stdin(&mut self, bytes_sent: u64, bytes: &[u8]) -> anyhow::Result<()> {
        self.sender
            .send(stdin_item_request(&self.accepted, bytes_sent, bytes))
            .await?;
        self.wait_until_the_stdin_was_taken(bytes_sent + bytes.len() as u64 - 1)
            .await
    }
}

/// The cancellation terminals in the oplog of an agent, in oplog order.
async fn stream_cancels(
    executor: &TestWorkerExecutor,
    worker_id: &golem_common::model::AgentId,
) -> anyhow::Result<Vec<golem_common::model::durable_stream::StreamTerminalRecord>> {
    use golem_common::model::durable_stream::{StreamError, StreamTerminal, StreamTerminalRecord};
    let mut cancels = Vec::new();
    for entry in executor
        .get_oplog(
            &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
            OplogIndex::INITIAL,
        )
        .await?
    {
        if let PublicOplogEntry::StreamTerminal(terminal) = &entry.entry {
            let record = StreamTerminalRecord::from_value(terminal.record.value())
                .map_err(anyhow::Error::msg)?;
            if matches!(
                record.terminal,
                StreamTerminal::ConsumerCancelled { .. }
                    | StreamTerminal::Failed(StreamError::Cancelled)
                    | StreamTerminal::Failed(StreamError::Interrupted(_))
            ) {
                cancels.push(record);
            }
        }
    }
    Ok(cancels)
}

/// Starts an executor that has the native test tool as `native-streaming`, with the component
/// whose agents may call it.
async fn start_an_executor_with_the_native_streaming_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
) -> anyhow::Result<(
    TestContext,
    Arc<TestEnvironmentStateService>,
    TestWorkerExecutor,
    golem_common::model::component::ComponentId,
)> {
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
            streaming,
            native_test_tool_metadata(),
        )),
    );
    Ok((context, environment_state, executor, caller_component.id))
}

/// Starts `native-streaming run` in `mode` from outside a new agent. The body is a native one:
/// a host task reads the stdin of the call for it. The client holds that stdin open.
async fn start_an_external_native_run(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    mode: &str,
) -> anyhow::Result<RunningExternalToolCall> {
    let (context, environment_state, executor, caller_component) =
        start_an_executor_with_the_native_streaming_tool(last_unique_id, deps, caller).await?;
    let worker_id = executor
        .start_agent(
            &caller_component,
            agent_key!("ToolStreamingCaller", "external-native"),
        )
        .await?;
    let (sender, responses, accepted) = start_external_run_of(
        &executor,
        &context,
        &worker_id.agent_id,
        "native-streaming",
        mode,
    )
    .await?;
    Ok(RunningExternalToolCall {
        context,
        environment_state,
        executor,
        worker_id,
        sender,
        responses,
        accepted,
        stdout: Vec::new(),
    })
}

/// A native tool body writes each chunk of its stdin to its stdout. It gets what the client
/// sent, and a clean end of the stdin ends its reading.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_native_tool_reads_the_stdin_of_a_client_call_to_its_clean_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut call = start_an_external_native_run(last_unique_id, deps, caller, "echo").await?;
    call.read_stdout_until_it_is("native:").await?;
    call.send_to_the_stdin(0, b"abc").await?;
    call.send_to_the_stdin(3, b"de").await?;
    call.sender
        .send(stdin_close_request_after(
            &call.accepted,
            StdinClose::End,
            5,
        ))
        .await?;
    call.stdout.extend(
        stdout_of_a_successful_run(&mut call.responses, "the end of the native call").await?,
    );
    assert_eq!(String::from_utf8_lossy(&call.stdout), "native:abcde");
    let cancels = stream_cancels(&call.executor, &call.worker_id.agent_id).await?;
    assert!(
        cancels.is_empty(),
        "nothing cancels a stdin that was read to its clean end: {cancels:?}"
    );
    Ok(())
}

/// The client cancels the stdin of a call to a native tool body. The body's read must give the
/// cancel, not the end of the stream: this tool fails on a read that fails, and it would end
/// with a success on a clean end.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_native_tool_reads_a_cancelled_stdin_of_a_client_call_as_cancelled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut call = start_an_external_native_run(last_unique_id, deps, caller, "echo").await?;
    call.read_stdout_until_it_is("native:").await?;
    call.send_to_the_stdin(0, b"abc").await?;
    call.sender
        .send(stdin_close_request_after(
            &call.accepted,
            StdinClose::Cancel,
            3,
        ))
        .await?;
    let failure = stdout_of_a_successful_run(&mut call.responses, "the end of the native call")
        .await
        .expect_err("the tool read a clean end for a stdin that the client cancelled");
    let failure = format!("{failure:#}");
    assert!(
        failure.contains("ByteStreamFailure::Failed(\\\"stream producer failed\\\")"),
        "the call did not fail on the interrupted read of the tool: {failure}"
    );
    Ok(())
}

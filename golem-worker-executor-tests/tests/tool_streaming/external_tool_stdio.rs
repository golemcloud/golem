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

use super::support::{
    RustProviderFixture, SUSPEND_CHECK_INTERVAL, ToolCallerFixture, set_tool_filesystem_access,
    string_input,
};
use super::*;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, ExternalToolInvocation, InvocationAccepted, InvocationResponse,
    StreamTerminalAuthor as ProtoTerminalAuthor,
};
use golem_common::model::AgentId;
use golem_common::model::durable_stream::{
    LocalStreamId, StreamId, StreamTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
};
use golem_schema::schema::IntoTypedSchemaValue;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::durable_host::durable_session::durable_stream_mapping_from_proto;
use golem_worker_executor_test_utils::Teardown;
use test_r::{test, timeout};
use tokio::sync::mpsc;

/// How the client closes the stdin of an external tool call.
#[derive(Clone)]
pub(super) enum StdinClose {
    Cancel,
    End,
    Terminal(StreamTerminal),
}

/// What `streaming run` writes to stdout first in the modes that these tests use.
pub(super) const RUN_MARKER: &[u8] = b"marker:";

/// How long the client waits for the responses of an external tool call session.
const SESSION_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// An agent of its own executor that has the `streaming` tool.
pub struct StreamingToolAgent {
    pub context: TestContext,
    pub executor: TestWorkerExecutor,
    pub worker_id: OwnedAgentId,
}

/// The client side of an accepted external tool call session: the sender of its requests, its
/// responses and its acceptance.
pub(super) struct ExternalToolSession {
    pub(super) sender: mpsc::Sender<InvocationRequest>,
    pub(super) responses: tonic::Streaming<InvocationResponse>,
    pub(super) accepted: InvocationAccepted,
}

/// An external tool call whose body runs: its marker arrived on stdout, and the client holds
/// its stdin open.
pub struct RunningExternalToolCall {
    pub agent: StreamingToolAgent,
    pub session: ExternalToolSession,
    pub stdout: Vec<u8>,
}

/// An external tool call that ended with a success, with what a test needs to go on with its
/// agent.
pub struct EndedExternalToolCall {
    pub stdout_after_marker: String,
    pub agent: StreamingToolAgent,
}

/// The accepted stream of `role`. Panics when the acceptance has no such stream.
fn stream_mapping(
    accepted: &InvocationAccepted,
    role: ToolByteStreamRole,
) -> &DurableStreamMapping {
    accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(role as i32))
        .unwrap_or_else(|| panic!("the acceptance has a {role:?} stream"))
}

/// The stream terminal records in the oplog of `worker_id`, with their oplog index, in oplog
/// order.
async fn stream_terminals_of(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<Vec<(OplogIndex, StreamTerminalRecord)>> {
    executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .stream_terminal_records()
}

/// Starts `streaming run` in `mode` from outside the agent, with stdin and stdout attached.
pub async fn start_external_streaming_run(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &AgentId,
    mode: &str,
) -> anyhow::Result<ExternalToolSession> {
    start_external_run_of(executor, context, worker_id, "streaming", mode).await
}

/// Starts the command `run` of the tool `tool` in `mode` from outside the agent, with stdin and
/// stdout attached.
pub(super) async fn start_external_run_of(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &AgentId,
    tool: &str,
    mode: &str,
) -> anyhow::Result<ExternalToolSession> {
    let input = filesystem_tool_input(vec![string_input("mode", mode)]);
    start_external_tool_command(
        executor, context, worker_id, tool, "run", input, true, false,
    )
    .await
}

/// Starts `command` of the tool `tool` from outside the agent, with stdout attached, and stdin
/// and stderr when `stdin` and `stderr` are set.
pub(super) async fn start_external_tool_command(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    worker_id: &AgentId,
    tool: &str,
    command: &str,
    input: TypedSchemaValue,
    stdin: bool,
    stderr: bool,
) -> anyhow::Result<ExternalToolSession> {
    let metadata = executor
        .get_worker_metadata(&OwnedAgentId::new(
            executor.context.default_environment_id,
            worker_id,
        ))
        .await?;
    let key = IdempotencyKey::fresh();
    let (sender, receiver) = mpsc::channel(8);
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
                    stdin,
                    stdout: true,
                    stderr,
                    fresh_owner: false,
                    expected_deployment_revision: None,
                    refuse_provisioned_files: false,
                    env_overlay: Default::default(),
                    admitted_activation: None,
                }),
                request_key: Some(
                    InvocationRequestKey::external(executor.idempotency_scope(), Some(&key)).into(),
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
    Ok(ExternalToolSession {
        sender,
        responses,
        accepted,
    })
}

async fn local_stream_id_of_external_role(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
    accepted: &InvocationAccepted,
    role: ToolByteStreamRole,
) -> anyhow::Result<LocalStreamId> {
    let mapping = stream_mapping(accepted, role);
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
pub(super) fn stdin_close_request(
    accepted: &InvocationAccepted,
    close: StdinClose,
) -> InvocationRequest {
    let stdin = stream_mapping(accepted, ToolByteStreamRole::Stdin);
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
pub(super) async fn stdout_of_a_successful_run(
    responses: &mut tonic::Streaming<InvocationResponse>,
    awaited: &str,
) -> anyhow::Result<Vec<u8>> {
    stdout_of_a_successful_run_with_terminal(responses, awaited, None).await
}

async fn stdout_of_a_successful_run_with_terminal(
    responses: &mut tonic::Streaming<InvocationResponse>,
    awaited: &str,
    expected_terminal: Option<(u64, StreamTerminal)>,
) -> anyhow::Result<Vec<u8>> {
    within(SESSION_READ_TIMEOUT, awaited, async {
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
                        assert_eq!(end.authored_by, ProtoTerminalAuthor::Host as i32);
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
    .await?
}

/// Starts an executor and a new agent that has the `streaming` tool.
pub async fn start_an_agent_with_the_streaming_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    name: &str,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<StreamingToolAgent> {
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, overrides).await?;
    let mut deployment = fixture.provider_deployment();
    // The tool may use the files of the agent, as bash may.
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let worker_id = fixture
        .executor
        .start_agent(&fixture.caller.id, agent_key!("ToolStreamingCaller", name))
        .await?;
    Ok(StreamingToolAgent {
        context: fixture.context,
        executor: fixture.executor,
        worker_id,
    })
}

/// Starts `streaming run` in `mode` from outside a new agent and waits for the marker on
/// stdout: the tool body runs, and the client holds its stdin open.
pub async fn start_an_external_tool_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    mode: &str,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<RunningExternalToolCall> {
    let agent = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        &format!("external-{mode}"),
        overrides,
    )
    .await?;
    start_an_external_tool_call_on(agent, mode).await
}

/// Starts `streaming run` in `mode` from outside `agent` and waits for the marker on stdout.
async fn start_an_external_tool_call_on(
    agent: StreamingToolAgent,
    mode: &str,
) -> anyhow::Result<RunningExternalToolCall> {
    let mut session = start_external_streaming_run(
        &agent.executor,
        &agent.context,
        &agent.worker_id.agent_id,
        mode,
    )
    .await?;
    let mut stdout = Vec::new();
    within(SESSION_READ_TIMEOUT, "the marker on stdout", async {
        while stdout.len() < RUN_MARKER.len() {
            match session
                .responses
                .message()
                .await?
                .map(|response| response.response)
            {
                Some(Some(invocation_response::Response::OutputItem(item))) => {
                    stdout.extend(item.packed_u8);
                }
                other => anyhow::bail!("expected the marker on stdout, got {other:?}"),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    anyhow::ensure!(
        stdout == RUN_MARKER,
        "expected the marker on stdout, got {stdout:?}"
    );
    Ok(RunningExternalToolCall {
        agent,
        session,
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
        agent,
        session:
            ExternalToolSession {
                sender,
                mut responses,
                accepted,
            },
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
        agent,
    })
}

/// A deployment that a tool start names can have a tool that the agent's current deployment does
/// not have, so the executor refuses such a pinned start as a revision mismatch, not as a missing
/// tool, and accepts nothing.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_pinned_start_of_a_tool_that_the_deployment_lacks_is_a_revision_mismatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agent = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        "pinned-missing-tool",
        TestExecutorOverrides::default(),
    )
    .await?;
    let metadata = agent.executor.get_worker_metadata(&agent.worker_id).await?;
    let start = |expected_deployment_revision| -> anyhow::Result<InvocationStart> {
        let key = IdempotencyKey::fresh();
        Ok(InvocationStart {
            target: Some(id_target(&agent.worker_id)),
            idempotency_key: Some(key.clone().into()),
            auth_ctx: Some(agent.executor.auth_ctx().into()),
            caller: Some(callers::account(agent.context.account_id).into()),
            environment_id: Some(agent.context.default_environment_id.into()),
            component_owner_account_id: Some(agent.context.account_id.into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            external_tool: Some(ExternalToolInvocation {
                tool_name: "not-deployed".to_string(),
                command_path: vec!["run".to_string()],
                input: Some(
                    filesystem_tool_input(Vec::new())
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                ),
                stdin: false,
                stdout: false,
                stderr: false,
                fresh_owner: false,
                expected_deployment_revision,
                refuse_provisioned_files: false,
                env_overlay: Default::default(),
                admitted_activation: None,
            }),
            request_key: Some(
                InvocationRequestKey::external(agent.executor.idempotency_scope(), Some(&key))
                    .into(),
            ),
            ..Default::default()
        })
    };

    let starts_before = agent
        .executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?
        .invocation_starts()
        .len();
    let pinned = agent
        .executor
        .invoke_agent_session(start(Some(999))?)
        .await
        .unwrap_err();
    let unpinned = agent
        .executor
        .invoke_agent_session(start(None)?)
        .await
        .unwrap_err();

    assert!(
        matches!(
            pinned.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::DeploymentRevisionMismatch { .. }),
                ..
            })
        ),
        "{pinned:#}"
    );
    assert!(
        matches!(
            unpinned.invocation_error(),
            Some(InvocationError::Rejected {
                worker_error: Some(WorkerExecutorError::InvalidRequest { .. }),
                ..
            })
        ),
        "{unpinned:#}"
    );
    assert_eq!(
        agent
            .executor
            .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
            .await?
            .invocation_starts()
            .len(),
        starts_before,
        "a refused start starts nothing"
    );
    Ok(())
}

/// A start from outside the agent runs a tool that the deployment declares, also when the
/// deployment does not bind the tool to the agent's type: a binding only grants guest calls.
#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn an_external_start_runs_a_tool_that_is_not_bound_to_the_agent_type(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
            .await?;
    let mut deployment = fixture.provider_deployment_bound_to("OtherCaller");
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    fixture.deploy(deployment);
    let worker_id = fixture
        .executor
        .start_agent(
            &fixture.caller.id,
            agent_key!("ToolStreamingCaller", "unbound"),
        )
        .await?;
    let call = start_an_external_tool_call_on(
        StreamingToolAgent {
            context: fixture.context,
            executor: fixture.executor,
            worker_id,
        },
        "stdin-or-spin",
    )
    .await?;
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::End).await?;
    assert_eq!(ended.stdout_after_marker, "stdin-eof");
    Ok(())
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
                config.suspend.wait_suspend_check_interval = SUSPEND_CHECK_INTERVAL;
            })),
            ..Default::default()
        },
    )
    .await?;
    // A wait on external input is passive, so the owner of a tool that waits on its stdin and a
    // long clock suspends. The cancel then wakes the owner, and the replayed body must see it
    // where the live body would: after the clock's recorded calls.
    let owned = OwnedAgentId::new(
        call.agent.context.default_environment_id,
        &call.agent.worker_id.agent_id,
    );
    let loads = call
        .agent
        .executor
        .instance_load_count(&call.agent.worker_id.agent_id);
    within(
        Duration::from_secs(15),
        "the owner to suspend and unload",
        async {
            call.agent
                .executor
                .wait_for_status(&owned, AgentStatus::Suspended, Duration::from_secs(10))
                .await?;
            while call.agent.executor.worker_is_loaded(&owned).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        },
    )
    .await??;
    let ended = close_the_stdin_of_an_external_tool_call(call, StdinClose::Cancel).await?;
    assert_eq!(
        ended.stdout_after_marker,
        "stdin-failed:ByteStreamFailure::Failed(\"stream producer cancelled\")"
    );
    assert!(
        ended
            .agent
            .executor
            .instance_load_count(&ended.agent.worker_id.agent_id)
            > loads,
        "the cancel did not reconstruct the suspended owner"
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
            &call.agent.executor,
            &call.agent.worker_id.agent_id,
            &call.session.accepted,
            ToolByteStreamRole::Stdin,
        )
        .await?;
        let ended =
            close_the_stdin_of_an_external_tool_call(call, StdinClose::Terminal(terminal.clone()))
                .await?;
        assert_eq!(ended.stdout_after_marker, expected_stdout, "{terminal:?}");
        let matching = stream_terminals_of(&ended.agent.executor, &ended.agent.worker_id)
            .await?
            .into_iter()
            .map(|(_, record)| record)
            .filter(|record| record.stream_id == stdin_id)
            .collect::<Vec<_>>();
        assert_eq!(
            matching.len(),
            1,
            "the original stdin terminal: {terminal:?}"
        );
        assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Guest);
        assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
        assert_eq!(matching[0].sequence, 0);
        assert_eq!(matching[0].terminal, terminal);
        the_agent_answers_after_a_restart(ended, "streaming").await?;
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
            &call.agent.executor,
            &call.agent.worker_id.agent_id,
            &call.session.accepted,
            ToolByteStreamRole::Stdout,
        )
        .await?;
        let RunningExternalToolCall {
            agent,
            session:
                ExternalToolSession {
                    sender,
                    mut responses,
                    accepted,
                },
            mut stdout,
        } = call;
        let stdout_id = stream_mapping(&accepted, ToolByteStreamRole::Stdout).transport_stream_id;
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
        let matching = stream_terminals_of(&agent.executor, &agent.worker_id)
            .await?
            .into_iter()
            .map(|(_, record)| record)
            .filter(|record| record.stream_id == durable_stdout_id)
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "the original stdout terminal: {mode}");
        assert_eq!(matching[0].authored_by, StreamTerminalAuthor::Host);
        assert_eq!(matching[0].origin, StreamTerminalOrigin::Source);
        assert_eq!(matching[0].sequence, RUN_MARKER.len() as u64);
        assert_eq!(matching[0].terminal, terminal);
        drop(sender);
        drop(responses);
        the_agent_answers_after_a_restart(
            EndedExternalToolCall {
                stdout_after_marker: String::new(),
                agent,
            },
            "streaming",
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
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_tool_attachment_bytes = 64;
            config.retry.max_attempts = 0;
        })),
        ..Default::default()
    };
    let StreamingToolAgent {
        context,
        executor,
        worker_id,
    } = start_an_agent_with_the_streaming_tool(
        last_unique_id,
        deps,
        provider,
        caller,
        "external-stdout-attachment-limit",
        overrides,
    )
    .await?;
    let input = filesystem_tool_input(vec![string_input(
        "path",
        "stdout-over:/external-stdout-limit.bin",
    )]);
    let ExternalToolSession {
        sender,
        mut responses,
        accepted,
    } = start_external_tool_command(
        &executor,
        &context,
        &worker_id.agent_id,
        "capable-streaming",
        "run-capable",
        input,
        true,
        false,
    )
    .await?;
    let durable_stdout_id = local_stream_id_of_external_role(
        &executor,
        &worker_id.agent_id,
        &accepted,
        ToolByteStreamRole::Stdout,
    )
    .await?;
    let stdout_id = stream_mapping(&accepted, ToolByteStreamRole::Stdout).transport_stream_id;
    sender
        .send(stdin_close_request(&accepted, StdinClose::End))
        .await?;
    let terminal = StreamTerminal::Failed(StreamError::ResourceExhausted(
        "tool output attachment limit".into(),
    ));
    within(
        SESSION_READ_TIMEOUT,
        "the end of the call at the attachment limit",
        async {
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
                        let Some(invocation_session_result::Result::ToolResult(result)) =
                            result.result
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
        },
    )
    .await??;
    let matching = stream_terminals_of(&executor, &worker_id)
        .await?
        .into_iter()
        .map(|(_, record)| record)
        .filter(|record| record.stream_id == durable_stdout_id)
        .collect::<Vec<_>>();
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
        EndedExternalToolCall {
            stdout_after_marker: String::new(),
            agent: StreamingToolAgent {
                context,
                executor,
                worker_id,
            },
        },
        "streaming",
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
    the_agent_answers_after_a_restart(cancelled, "streaming").await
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
    the_agent_answers_after_a_restart(closed, "streaming").await
}

/// Reads the stdout of a running external tool call until what it wrote after the marker ends
/// with `expected`.
async fn read_stdout_of_an_external_tool_call_until(
    call: &mut RunningExternalToolCall,
    expected: &[u8],
) -> anyhow::Result<()> {
    within(
        SESSION_READ_TIMEOUT,
        format!("{} on stdout", String::from_utf8_lossy(expected)),
        async {
            while !call.stdout[RUN_MARKER.len()..].ends_with(expected) {
                match call
                    .session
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
        },
    )
    .await?
}

/// Restarts the executor of an ended external tool call and calls the agent again. The new
/// executor has no agent in memory: the call loads the agent, and the load replays the ended
/// call from the journals. The replay must neither fail the agent nor leave the new call
/// without an answer.
pub async fn the_agent_answers_after_a_restart(
    ended: EndedExternalToolCall,
    tool: &str,
) -> anyhow::Result<()> {
    let EndedExternalToolCall {
        agent:
            StreamingToolAgent {
                context,
                executor,
                worker_id,
            },
        ..
    } = ended;
    let terminals_before_restart = stream_terminals_of(&executor, &worker_id).await?;
    assert!(
        !terminals_before_restart.is_empty(),
        "the completed tool call must have committed stream terminals before reconstruction"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let mut session =
        start_external_run_of(&executor, &context, &worker_id.agent_id, tool, "empty").await?;
    session
        .sender
        .send(stdin_close_request(&session.accepted, StdinClose::End))
        .await?;
    let next_call = stdout_of_a_successful_run(
        &mut session.responses,
        "the end of the call after the restart",
    )
    .await;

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
    let recovered_terminals = oplog.stream_terminal_records()?;
    for (index, expected) in terminals_before_restart {
        let recovered = recovered_terminals
            .iter()
            .filter(|(_, record)| record.stream_id == expected.stream_id)
            .cloned()
            .collect::<Vec<_>>();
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
    let StreamingToolAgent {
        context,
        executor,
        worker_id,
    } = start_an_agent_with_the_streaming_tool(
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
        let mut session =
            start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
        stdout_of_a_successful_run(
            &mut session.responses,
            &format!("the end of call {call} with an open stdin"),
        )
        .await?;
    }
    assert_eq!(
        executor.instance_load_count(&worker_id.agent_id),
        loads,
        "the agent was restarted between the calls"
    );

    // The next call loads the agent on a new executor, and the load replays the three calls.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut session =
        start_external_streaming_run(&executor, &context, &worker_id.agent_id, "empty").await?;
    let next_call = stdout_of_a_successful_run(
        &mut session.responses,
        "the end of the call after the restart",
    )
    .await;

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

/// The request with which the client sends `bytes` to the stdin of an accepted external tool
/// call, after `bytes_sent` earlier bytes.
fn stdin_item_request(
    accepted: &InvocationAccepted,
    bytes_sent: u64,
    bytes: &[u8],
) -> InvocationRequest {
    let stdin = stream_mapping(accepted, ToolByteStreamRole::Stdin);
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
pub fn stdin_close_request_after(
    accepted: &InvocationAccepted,
    close: StdinClose,
    bytes_sent: u64,
) -> InvocationRequest {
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
    pub async fn read_stdout_until_it_is(&mut self, expected: &str) -> anyhow::Result<()> {
        within(
            SESSION_READ_TIMEOUT,
            format!("{expected:?} on stdout"),
            async {
                while self.stdout.len() < expected.len() {
                    match self
                        .session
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
            },
        )
        .await??;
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
        within(
            SETTLE_TIMEOUT,
            "the call to take the stdin of the client",
            async {
                loop {
                    match self
                        .session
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
                            anyhow::bail!(
                                "the session ended before it took the stdin of the client"
                            )
                        }
                    }
                }
            },
        )
        .await?
    }

    /// The client sends `bytes` to the stdin, after `bytes_sent` earlier bytes, and waits until
    /// the session has taken them.
    async fn send_to_the_stdin(&mut self, bytes_sent: u64, bytes: &[u8]) -> anyhow::Result<()> {
        self.session
            .sender
            .send(stdin_item_request(
                &self.session.accepted,
                bytes_sent,
                bytes,
            ))
            .await?;
        self.wait_until_the_stdin_was_taken(bytes_sent + bytes.len() as u64 - 1)
            .await
    }
}

/// The cancellation terminals in the oplog of an agent, in oplog order.
async fn stream_cancels(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
) -> anyhow::Result<Vec<StreamTerminalRecord>> {
    Ok(stream_terminals_of(
        executor,
        &OwnedAgentId::new(executor.context.default_environment_id, worker_id),
    )
    .await?
    .into_iter()
    .map(|(_, record)| record)
    .filter(|record| {
        matches!(
            record.terminal,
            StreamTerminal::ConsumerCancelled { .. }
                | StreamTerminal::Failed(StreamError::Cancelled)
                | StreamTerminal::Failed(StreamError::Interrupted(_))
        )
    })
    .collect())
}

/// Starts an executor that has the native test tool as `native-streaming`, with the component
/// whose agents may call it.
async fn start_an_executor_with_the_native_streaming_tool(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
) -> anyhow::Result<ToolCallerFixture> {
    let mut streaming = native_streaming_tool_metadata();
    streaming.commands.nodes[0].name = "native-streaming".to_string();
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
    fixture.deploy(native_deployment_state(
        fixture.context.account_id,
        "ToolStreamingCaller",
        streaming,
        native_test_tool_metadata(),
    ));
    Ok(fixture)
}

/// Starts `native-streaming run` in `mode` from outside a new agent. The body is a native one:
/// a host task reads the stdin of the call for it. The client holds that stdin open.
pub async fn start_an_external_native_run(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    mode: &str,
) -> anyhow::Result<RunningExternalToolCall> {
    let fixture =
        start_an_executor_with_the_native_streaming_tool(last_unique_id, deps, caller).await?;
    let worker_id = fixture
        .executor
        .start_agent(
            &fixture.caller.id,
            agent_key!("ToolStreamingCaller", "external-native"),
        )
        .await?;
    let session = start_external_run_of(
        &fixture.executor,
        &fixture.context,
        &worker_id.agent_id,
        "native-streaming",
        mode,
    )
    .await?;
    Ok(RunningExternalToolCall {
        agent: StreamingToolAgent {
            context: fixture.context,
            executor: fixture.executor,
            worker_id,
        },
        session,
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
    call.session
        .sender
        .send(stdin_close_request_after(
            &call.session.accepted,
            StdinClose::End,
            5,
        ))
        .await?;
    call.stdout.extend(
        stdout_of_a_successful_run(&mut call.session.responses, "the end of the native call")
            .await?,
    );
    assert_eq!(String::from_utf8_lossy(&call.stdout), "native:abcde");
    let cancels = stream_cancels(&call.agent.executor, &call.agent.worker_id.agent_id).await?;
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
    call.session
        .sender
        .send(stdin_close_request_after(
            &call.session.accepted,
            StdinClose::Cancel,
            3,
        ))
        .await?;
    let failure =
        stdout_of_a_successful_run(&mut call.session.responses, "the end of the native call")
            .await
            .expect_err("the tool read a clean end for a stdin that the client cancelled");
    let failure = format!("{failure:#}");
    assert!(
        failure.contains("ByteStreamFailure::Failed(\\\"stream producer failed\\\")"),
        "the call did not fail on the interrupted read of the tool: {failure}"
    );
    Ok(())
}

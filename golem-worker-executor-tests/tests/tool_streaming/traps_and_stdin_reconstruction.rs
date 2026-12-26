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

//! The Rust generated tool client, isolated tool traps, and the reconstruction of unread stdin,
//! large and retained tool output across crashes, restarts and forks.

use super::support::{
    CALLER_AGENT_TYPE, ELECTION_PENDING_WINDOW, ENTITY_INVOKE_FN, RustProviderFixture,
    StreamEvidence, TOOL_OUTPUT_WRITE_FN, assert_evidence, assert_no_active_tool_work,
    extracted_metadata, fast_retry, is_start_of, reach_awaiting_promise, report_active_on_timeout,
    rust_provider_deployment, wait_for_active_tool_operations,
    wait_for_promise_checkpoint_to_await,
};
use super::*;
use crate::agent::invoke_and_await_agent_by_id;
use crate::fork::start_with_local_resume_and;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::durable_stream::StreamConsumerObservation;
use golem_common::model::oplog::attachment::{
    ByteStreamCloseCause, ToolAttachmentReadObservation, ToolAttachmentReadOutcome,
    ToolAttachmentSlot,
};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{AgentError, HostResponseToolAttachmentClosed, OplogPayload};
use golem_test_framework::dsl::{assert_pending_for, poll_until};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{ReplayAdmissionGateHandle, Teardown, assert_worker_error};
use test_r::{test, timeout};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Barrier, mpsc};
use tokio_util::task::AbortOnDropHandle;

/// The host function that writes one chunk to a tool's stdin.
const TOOL_STDIN_WRITE_FN: &str = "golem::tool::host::tool-stdin-writer::write";
/// The host function that waits until a tool's stdin closes.
const TOOL_STDIN_CLOSED_WAIT_FN: &str = "golem::tool::host::tool-stdin-closed::wait";

/// How long the live client test waits for each upload signal of the gated HTTP server.
const UPLOAD_SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a diagnostic read after a timed-out call may take.
const DIAGNOSTIC_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the memory-pressure victim may take to grow to its working set.
const VICTIM_GROWTH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a large stream may take to finish after its last crash.
const RECOVERED_STREAM_TIMEOUT: Duration = Duration::from_secs(120);
/// How often a sleeping oplog or load-count wait reads again.
const OPLOG_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The number of 4 KiB chunks that the provider's `large` stream writes.
const LARGE_OUTPUT_CHUNKS: usize = 512;
/// The tool attachment capacity of the unread stdin and piped output tests.
const UNREAD_STDIN_CAPACITY: u32 = 64;

/// What the gated HTTP handler shares: a barrier that holds each upload after its first chunk
/// until both uploads have it, and the channels that report, by tag, the first chunk and the
/// complete body of each upload.
#[derive(Clone)]
struct HttpGateState {
    barrier: Arc<Barrier>,
    first: mpsc::UnboundedSender<(String, Vec<u8>)>,
    complete: mpsc::UnboundedSender<(String, Vec<u8>)>,
}

async fn gated_http_stream(State(state): State<HttpGateState>, request: Request) -> Response<Body> {
    let tag = request.uri().path().trim_start_matches('/').to_string();
    let mut request_body = request.into_body().into_data_stream();
    let first = request_body
        .next()
        .await
        .expect("gated HTTP request has an initial body chunk")
        .expect("read gated HTTP request body");
    state
        .first
        .send((tag.clone(), first.to_vec()))
        .expect("record initial gated HTTP upload");
    state.barrier.wait().await;

    let (response_tx, response_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let mut received = first.to_vec();
        response_tx
            .send(Ok::<_, Infallible>(Bytes::from(format!("http-{tag}:"))))
            .await
            .expect("send gated HTTP response marker");
        response_tx
            .send(Ok::<_, Infallible>(first))
            .await
            .expect("echo initial gated HTTP upload");
        while let Some(chunk) = request_body.next().await {
            let chunk = chunk.expect("read remaining gated HTTP request body");
            received.extend_from_slice(&chunk);
            response_tx
                .send(Ok::<_, Infallible>(chunk))
                .await
                .expect("echo remaining gated HTTP upload");
        }
        state
            .complete
            .send((tag, received))
            .expect("record completed gated HTTP upload");
    });

    Response::builder()
        .status(200)
        .body(Body::from_stream(ReceiverStream::new(response_rx)))
        .expect("build gated HTTP response")
}

/// An HTTP server that echoes two concurrent uploads, `POST /{tag}`, behind a barrier that their
/// first chunks pass together. Dropping it stops the server.
struct GatedHttpServer {
    server: LocalHttpServer,
    first_uploads: mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    complete_uploads: mpsc::UnboundedReceiver<(String, Vec<u8>)>,
}

impl GatedHttpServer {
    async fn start() -> anyhow::Result<Self> {
        let (first, first_uploads) = mpsc::unbounded_channel();
        let (complete, complete_uploads) = mpsc::unbounded_channel();
        let app = Router::new()
            .route("/{tag}", post(gated_http_stream))
            .with_state(HttpGateState {
                barrier: Arc::new(Barrier::new(2)),
                first,
                complete,
            });
        Ok(Self {
            server: LocalHttpServer::serve(app).await?,
            first_uploads,
            complete_uploads,
        })
    }
}

/// A TCP server that answers each connection with one byte: 0 for the first connection, 1 for
/// every later one. A tool body that traps once reads it to know whether it already trapped.
/// Dropping it stops accepting connections.
struct TrapAttemptServer {
    port: u16,
    _task: AbortOnDropHandle<()>,
}

impl TrapAttemptServer {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind trap-attempt server");
        let port = listener.local_addr().expect("trap-attempt address").port();
        let attempts = AtomicUsize::new(0);
        let task = tokio::spawn(async move {
            loop {
                let (mut connection, _) = listener
                    .accept()
                    .await
                    .expect("accept trap-attempt connection");
                connection
                    .write_all(&[u8::from(attempts.fetch_add(1, Ordering::SeqCst) != 0)])
                    .await
                    .expect("write trap-attempt response");
            }
        });
        Self {
            port,
            _task: AbortOnDropHandle::new(task),
        }
    }
}

/// The `golem::entity::invoke` `Start` entries whose parent is the `Start` at
/// `invocation_start`, in oplog order.
fn entity_starts_of_invocation(
    oplog: &[PublicOplogEntryWithIndex],
    invocation_start: OplogIndex,
) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.parent_start_index == Some(invocation_start)
                    && start.function_name == ENTITY_INVOKE_FN =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

/// Commits and reads the oplog of `worker` until some `Start` of `function_name` has no `End`.
/// A `Cancelled` does not end the wait.
async fn wait_for_start_without_end(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    function_name: &str,
) -> anyhow::Result<()> {
    let what = format!("a `{function_name}` Start without an End");
    within(
        SETTLE_TIMEOUT,
        &what,
        spin_until(SETTLE_TIMEOUT, &what, || async {
            let entries = executor.committed_oplog(worker).await?;
            let ended = entries
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => Some(end.start_index),
                    _ => None,
                })
                .collect::<BTreeSet<_>>();
            if entries.iter().any(|entry| {
                is_start_of(&entry.entry, function_name) && !ended.contains(&entry.oplog_index)
            }) {
                Ok(Ok(()))
            } else {
                Ok(Err(format!("every `{function_name}` Start has an End")))
            }
        }),
    )
    .await??;
    Ok(())
}

/// One decoded `ToolAttachmentRead` entry.
struct AttachmentRead {
    index: OplogIndex,
    observation: ToolAttachmentReadObservation,
    payload: Option<Vec<u8>>,
}

/// Every `ToolAttachmentRead` entry of `oplog`, decoded, in oplog order. Panics when one does not
/// decode.
fn tool_attachment_reads(oplog: &[PublicOplogEntryWithIndex]) -> Vec<AttachmentRead> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::ToolAttachmentRead(read) => Some(AttachmentRead {
                index: entry.oplog_index,
                observation: ToolAttachmentReadObservation::from_value(read.observation.value())
                    .expect("decode attachment observation"),
                payload: read.payload.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Whether `observation` is a read that the owner's own guest made, outside any entity.
fn is_primary_guest_read(observation: &StreamConsumerObservation) -> bool {
    matches!(
        observation,
        StreamConsumerObservation::Guest {
            parent_start_index: None,
            ..
        }
    )
}

/// The reads of `oplog` that the owner's own guest made, outside any entity.
fn primary_reads(oplog: &[PublicOplogEntryWithIndex]) -> Vec<AttachmentRead> {
    tool_attachment_reads(oplog)
        .into_iter()
        .filter(|read| is_primary_guest_read(&read.observation.observation))
        .collect()
}

/// The bytes of the provider's `large` stream: [`LARGE_OUTPUT_CHUNKS`] chunks of 4 KiB, chunk
/// `i` filled with `i % 251`.
fn large_tool_output() -> Vec<u8> {
    (0..LARGE_OUTPUT_CHUNKS as u32)
        .flat_map(|index| std::iter::repeat_n((index % 251) as u8, 4096))
        .collect()
}

/// The `rust-live` caller agent of the live client test.
struct LiveAgent {
    key: ParsedAgentKey,
    worker: OwnedAgentId,
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn rust_generated_client_streams_live_and_handles_edges(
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
    let mut gated_http = GatedHttpServer::start().await?;
    let trap_attempts = TrapAttemptServer::start().await;
    fixture.deploy(fixture.provider_deployment());

    let key = agent_key!(CALLER_AGENT_TYPE, "rust-live");
    let env = HashMap::from([
        (
            "HTTP_GATE_PORT".to_string(),
            gated_http.server.port().to_string(),
        ),
        ("TRAP_ONCE_PORT".to_string(), trap_attempts.port.to_string()),
    ]);
    let worker = fixture
        .executor
        .start_agent_with(&fixture.caller.id, key.clone(), env, Vec::new())
        .await?;
    let agent = LiveAgent { key, worker };

    check_principal_context(&fixture, &agent).await?;
    check_live_stream_edges(&fixture, &agent).await?;
    check_gated_http_uploads(&fixture, &agent, &mut gated_http).await?;
    check_capable_contracts(&fixture, &agent).await?;
    check_stdout_drop_and_edges(&fixture, &agent).await?;
    check_nested_and_capable_cohorts(&fixture, &agent).await?;
    check_trap_once_consumes_effect_once(&fixture, &agent).await?;

    assert_no_active_tool_work(&fixture.executor, &agent.worker).await;
    drop(gated_http);
    drop(trap_attempts);
    Ok(())
}

async fn check_principal_context(
    fixture: &RustProviderFixture,
    agent: &LiveAgent,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let account = callers::account(AccountId::new());
    let principal_context: Vec<String> = executor
        .invoke_and_await_agent_as_caller(
            &fixture.caller,
            &agent.key,
            account.clone(),
            "principal_context",
            data_value!(),
        )
        .await?
        .into_typed()?;
    // The agent sees the account in both roles. The tool that it calls keeps the account as the
    // original caller and sees the agent, and the tool that this tool calls sees the tool.
    let caller_agent = callers::agent_in(
        agent.worker.agent_id,
        agent.key.agent_type.clone(),
        executor
            .get_worker_metadata(&agent.worker)
            .await?
            .fingerprint,
        fixture.context.default_environment_id,
    )
    .immediate;
    let tool = callers::tool_principal(fixture.context.default_environment_id, "streaming");
    assert_eq!(
        principal_context,
        [
            callers::caller_text(&account),
            callers::caller_text(&Caller {
                immediate: caller_agent,
                ..account.clone()
            }),
            callers::caller_text(&Caller {
                immediate: tool,
                ..account
            }),
        ]
    );
    Ok(())
}

async fn check_live_stream_edges(
    fixture: &RustProviderFixture,
    agent: &LiveAgent,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let marker: StreamEvidence = report_active_on_timeout(
        executor,
        &agent.worker,
        "marker-before-EOF call",
        executor.invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "marker_before_eof",
            data_value!(b"first".to_vec(), b"second".to_vec()),
        ),
    )
    .await?
    .into_typed()?;
    assert_evidence(&marker, b"marker:firstsecond", 2, 11);

    let alternating_chunks = (0..128_u16)
        .map(|index| vec![(index % 251) as u8; 4096])
        .collect::<Vec<_>>();
    let alternating_output = alternating_chunks.concat();
    let alternating: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "alternating_echo",
            data_value!(128_u32, 4096_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(
        &alternating,
        &alternating_output,
        128,
        alternating_output.len() as u64,
    );

    let binary_input = vec![0, 1, 255, 128, 0, 13, 10];
    let echo: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect",
            data_value!("echo", binary_input.clone(), 2_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&echo, &binary_input, 4, binary_input.len() as u64);

    let empty: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect",
            data_value!("empty", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&empty, b"", 0, 0);

    let binary: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect",
            data_value!("binary", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&binary, &[0, 255, 1, 128, 0, 13, 10, 254], 0, 0);

    let fragmented: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect",
            data_value!("fragmented", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&fragmented, &[b'f', b'r', b'a', b'g', 0, 255], 0, 0);

    let partial_error: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "result_before_stdout",
            data_value!("declared-error"),
        )
        .await?
        .into_typed()?;
    assert_eq!(partial_error.output, b"marker:");
    assert!(partial_error.completion.contains("Declared"));

    let concurrent: Vec<Vec<u8>> = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "two_live_calls",
            data_value!(b"left".to_vec(), b"right".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        concurrent,
        [b"marker:left".to_vec(), b"marker:right".to_vec()]
    );
    Ok(())
}

async fn check_gated_http_uploads(
    fixture: &RustProviderFixture,
    agent: &LiveAgent,
    gated_http: &mut GatedHttpServer,
) -> anyhow::Result<()> {
    let left_first = b"left-first\0".to_vec();
    let left_rest = vec![255, b'l', b'e', b'f', b't'];
    let right_first = b"right-first\0".to_vec();
    let right_rest = vec![128, b'r', b'i', b'g', b'h', b't'];
    let http: Vec<StreamEvidence> = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "two_http_calls",
            data_value!(
                left_first.clone(),
                left_rest.clone(),
                right_first.clone(),
                right_rest.clone()
            ),
        )
        .await?
        .into_typed()?;
    let left_body = [left_first.clone(), left_rest.clone()].concat();
    let right_body = [right_first.clone(), right_rest.clone()].concat();
    let left_output = [b"http-left:".as_slice(), left_body.as_slice()].concat();
    let right_output = [b"http-right:".as_slice(), right_body.as_slice()].concat();
    assert_evidence(&http[0], &left_output, 2, left_body.len() as u64);
    assert_evidence(&http[1], &right_output, 2, right_body.len() as u64);

    let mut initial_uploads = BTreeMap::new();
    let mut complete_uploads = BTreeMap::new();
    for _ in 0..2 {
        let (tag, bytes) = within(
            UPLOAD_SIGNAL_TIMEOUT,
            "the initial gated HTTP upload checkpoint",
            gated_http.first_uploads.recv(),
        )
        .await?
        .expect("initial gated HTTP upload channel closed");
        initial_uploads.insert(tag, bytes);

        let (tag, bytes) = within(
            UPLOAD_SIGNAL_TIMEOUT,
            "the completed gated HTTP upload checkpoint",
            gated_http.complete_uploads.recv(),
        )
        .await?
        .expect("completed gated HTTP upload channel closed");
        complete_uploads.insert(tag, bytes);
    }
    assert_eq!(
        initial_uploads,
        BTreeMap::from([
            ("left".to_string(), left_first),
            ("right".to_string(), right_first),
        ])
    );
    assert_eq!(
        complete_uploads,
        BTreeMap::from([
            ("left".to_string(), left_body),
            ("right".to_string(), right_body),
        ])
    );
    Ok(())
}

async fn check_capable_contracts(
    fixture: &RustProviderFixture,
    agent: &LiveAgent,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let capable_input = b"staged-capable-input".to_vec();
    let capable: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect_capable",
            data_value!("/capable.bin", capable_input.clone()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&capable, &capable_input, 1, capable_input.len() as u64);
    assert_eq!(
        executor
            .get_file_contents(&agent.worker, "/capable.bin")
            .await?,
        capable_input
    );

    let stdout_only_capable_input = b"stdout-only-capable".to_vec();
    let started_contracts: Vec<Vec<u8>> = within(
        SETTLE_TIMEOUT,
        "the started invocation contract checks",
        executor.invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "started_invocation_contracts",
            data_value!(
                "/stdout-only-capable.bin",
                stdout_only_capable_input.clone()
            ),
        ),
    )
    .await??
    .into_typed()?;
    assert_eq!(
        started_contracts,
        [
            Vec::new(),
            vec![b'f', b'r', b'a', b'g', 0, 255],
            b"cached-result".to_vec(),
            stdout_only_capable_input.clone(),
        ]
    );
    assert_eq!(
        executor
            .get_file_contents(&agent.worker, "/stdout-only-capable.bin")
            .await?,
        stdout_only_capable_input
    );
    Ok(())
}

async fn check_stdout_drop_and_edges(
    fixture: &RustProviderFixture,
    agent: &LiveAgent,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    eprintln!("starting stdout_drop_preserves_sibling");
    let stdout_drop_result = tokio::time::timeout(
        SETTLE_TIMEOUT,
        executor.invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "stdout_drop_preserves_sibling",
            data_value!(),
        ),
    )
    .await;
    let stdout_drop: Vec<String> = match stdout_drop_result {
        Ok(result) => result?.into_typed()?,
        Err(_) => {
            let owned_agent_id = &agent.worker;
            let active = tokio::time::timeout(
                DIAGNOSTIC_READ_TIMEOUT,
                executor.active_entity_metadata(owned_agent_id),
            )
            .await;
            let oplog = tokio::time::timeout(
                DIAGNOSTIC_READ_TIMEOUT,
                executor.get_oplog(owned_agent_id, OplogIndex::INITIAL),
            )
            .await;
            let oplog_tail = oplog.as_ref().ok().and_then(|result| {
                result
                    .as_ref()
                    .ok()
                    .map(|entries| entries.iter().rev().take(20).rev().collect::<Vec<_>>())
            });
            let oplog_error = match &oplog {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(_) => Some("oplog read timed out".to_string()),
            };
            anyhow::bail!(
                "stdout_drop_preserves_sibling timed out for {owned_agent_id}; active metadata: {active:#?}; committed oplog tail: {oplog_tail:#?}; oplog error: {oplog_error:#?}"
            )
        }
    };
    eprintln!("completed stdout_drop_preserves_sibling");
    assert_eq!(stdout_drop, ["blocked-writer-woke", "sibling-completed"]);

    let edge_lifecycles: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "edge_lifecycles",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        edge_lifecycles,
        [
            "large-collect",
            "early-stdin-close",
            "early-stdout-close",
            "source-failure",
            "no-stream",
            "optional-streams",
            "pre-dispatch-rejection",
            "unused-stdout",
        ]
    );
    Ok(())
}

async fn check_nested_and_capable_cohorts(
    fixture: &RustProviderFixture,
    agent: &LiveAgent,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let worker = &agent.worker;
    let nested: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect",
            data_value!("nested", b"nested-input".to_vec(), 2_u32),
        )
        .await?
        .into_typed()?;
    assert_eq!(nested.output, b"marker:nested-input");
    assert!(nested.chunks_read > 0);
    assert_eq!(nested.bytes_read, 19);
    assert!(!nested.output_closed);
    assert_eq!(nested.completion, "ok");

    let nested_capable_input = b"nested-capable-input".to_vec();
    let nested_capable: StreamEvidence = report_active_on_timeout(
        executor,
        worker,
        "nested capable parent-end call",
        executor.invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect",
            data_value!(
                "nested-capable-parent-end",
                nested_capable_input.clone(),
                2_u32
            ),
        ),
    )
    .await?
    .into_typed()?;
    assert_evidence(&nested_capable, b"nested-capable-started", 0, 0);
    assert_eq!(
        executor
            .get_file_contents(worker, "/nested-capable-parent-end.bin")
            .await?,
        nested_capable_input
    );
    let nested_oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    let entity_starts = nested_oplog
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) => Some((entry.oplog_index, params.parent_start_index)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        entity_starts.iter().any(|(_, parent)| {
            parent.is_some_and(|parent| entity_starts.iter().any(|(start, _)| *start == parent))
        }),
        "a nested tool Start must retain another entity Start as its oplog parent"
    );

    let capable_modes: Vec<String> = executor
        .invoke_and_await_agent(&fixture.caller, &agent.key, "capable_modes", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(
        capable_modes,
        [
            "synchronous",
            "reverse-synchronous",
            "out-of-start-order",
            "dropped-async",
            "cancelled-before-input-end",
            "fire-and-forget",
        ]
    );
    // The dropped asynchronous call and the fire-and-forget call run at once, in either order.
    let capable_order = executor
        .get_file_contents(worker, "/capable-order.log")
        .await?
        .to_vec();
    assert!(
        [b"R1R2S2S1P1P2".as_slice(), b"R1R2S2S1P2P1".as_slice()]
            .contains(&capable_order.as_slice()),
        "unexpected capable execution order {:?}",
        String::from_utf8_lossy(&capable_order)
    );
    for (path, expected) in [
        ("/capable-sync.bin", b"sync".as_slice()),
        ("/capable-r1.bin", b"reverse-first".as_slice()),
        ("/capable-r2.bin", b"reverse-second".as_slice()),
        ("/capable-s1.bin", b"first".as_slice()),
        ("/capable-s2.bin", b"second".as_slice()),
        ("/capable-dropped-async.bin", b"dropped-async".as_slice()),
        ("/capable-fire.bin", b"fire".as_slice()),
    ] {
        assert_eq!(executor.get_file_contents(worker, path).await?, expected);
    }
    assert!(
        executor
            .get_file_contents(worker, "/capable-cancelled.bin")
            .await
            .is_err(),
        "a call cancelled before its input ends must not finish its body"
    );

    let nested_lane_input = b"nested-lane-inheritance".to_vec();
    let nested_lane: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect_capable",
            data_value!(
                "nested-capable:/capable-nested-outer.bin",
                nested_lane_input.clone()
            ),
        )
        .await?
        .into_typed()?;
    assert_evidence(
        &nested_lane,
        &nested_lane_input,
        1,
        nested_lane_input.len() as u64,
    );
    for path in ["/capable-nested-inner.bin", "/capable-nested-outer.bin"] {
        assert_eq!(
            executor.get_file_contents(worker, path).await?,
            nested_lane_input
        );
    }
    let mut nested_order = capable_order.clone();
    nested_order.extend_from_slice(b"NO");
    assert_eq!(
        executor
            .get_file_contents(worker, "/capable-order.log")
            .await?,
        nested_order
    );
    Ok(())
}

async fn check_trap_once_consumes_effect_once(
    fixture: &RustProviderFixture,
    agent: &LiveAgent,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let worker = &agent.worker;
    let trap_once_oplog_start = executor.oplog_max_index(worker).await?;
    let trap_once_input = b"durable-capable-effect".to_vec();
    let trap_once: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent.key,
            "collect_capable",
            data_value!("trap-once:/capable-trap-once.bin", trap_once_input.clone()),
        )
        .await?
        .into_typed()?;
    assert_evidence(
        &trap_once,
        &trap_once_input,
        1,
        trap_once_input.len() as u64,
    );
    assert_eq!(
        executor
            .get_file_contents(worker, "/capable-trap-once.bin")
            .await?,
        trap_once_input
    );
    let trap_once_oplog = executor.get_oplog(worker, trap_once_oplog_start).await?;
    let trap_once_entity_starts = trap_once_oplog
        .starts_of(ENTITY_INVOKE_FN)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        trap_once_entity_starts.len(),
        1,
        "trap recovery must retain the original entity Start"
    );
    let durable_effects = trap_once_oplog.count_of(|entry| {
        matches!(
            entry,
            PublicOplogEntry::Start(params)
                if params.function_name == "golem::api::generate_idempotency-key"
                    && params.parent_start_index == Some(trap_once_entity_starts[0])
        )
    });
    assert_eq!(
        durable_effects, 1,
        "trap recovery must consume the recorded nested durable effect exactly once"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn rust_generated_client_raw_modes_settle_and_replay_without_repeated_effects(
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
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let raw_agent_id = agent_key!(CALLER_AGENT_TYPE, "rust-raw-modes");
    let raw_worker_id = executor
        .start_agent(&fixture.caller.id, raw_agent_id.clone())
        .await?;
    let raw_modes: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &raw_agent_id,
            "raw_modes_and_handles",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        raw_modes,
        [
            "invoke-and-await",
            "detached-native-call",
            "spawned-native-call"
        ]
    );

    let raw_handles: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &raw_agent_id,
            "raw_handle_lifecycles",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        raw_handles,
        [
            "out-of-order-get",
            "explicit-cancel",
            "result-detach",
            "stdout-detach",
            "stdout-operation-resume",
        ]
    );

    let observer_detach: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &raw_agent_id,
            "raw_observer_detach_and_fire_open",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        observer_detach,
        ["invoke-open-stdin", "invoke-and-await-observer-detach"]
    );
    let raw_oplog = executor
        .get_oplog(&raw_worker_id, OplogIndex::INITIAL)
        .await?;
    let raw_entity_starts = raw_oplog.starts_of(ENTITY_INVOKE_FN);
    assert!(raw_entity_starts.len() >= 9, "{raw_oplog:#?}");
    OplogRules::of(&raw_oplog)
        .calls(Calls::named(ENTITY_INVOKE_FN))
        .each_has(Terminals::at_least(1))
        .check();
    executor.simulated_crash(&raw_worker_id).await?;
    let _: String = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &raw_agent_id,
            "replay_probe",
            data_value!(),
        )
        .await?
        .into_typed()?;
    let replayed_raw_oplog = executor
        .get_oplog(&raw_worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        replayed_raw_oplog.starts_of(ENTITY_INVOKE_FN).len(),
        raw_entity_starts.len(),
        "replay after cancellation and observer/output detach repeated a tool effect"
    );
    if let Some(active) = executor.active_entity_metadata(&raw_worker_id).await {
        assert!(active.tool_operations.operations.is_empty());
        assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
    }
    executor.delete_worker(&raw_worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn rust_generated_client_interrupt_releases_held_tool_streams(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The backpressured provider writes 4 KiB chunks, each a durable call, so the capacity
    // bounds how many writes the unread stdout needs before the producer blocks.
    const CAPACITY: usize = 64 * 1024;

    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.limits.max_tool_attachment_bytes = CAPACITY;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    for (name, method, calls) in [
        ("interrupt-stdin", "hold_open_stdin", 3_u32),
        ("interrupt-stdout", "hold_unread_stdout", 1_u32),
    ] {
        let held_agent_id = agent_key!(CALLER_AGENT_TYPE, name);
        let held_worker = executor
            .start_agent(&fixture.caller.id, held_agent_id.clone())
            .await?;
        executor
            .invoke_agent(&fixture.caller, &held_agent_id, method, data_value!(calls))
            .await?;
        wait_for_active_tool_operations(executor, &held_worker, calls as usize).await?;
        if method == "hold_unread_stdout" {
            let what = "await-result-before-read to reach bounded backpressure";
            let stdout = within(
                SETTLE_TIMEOUT,
                what,
                spin_until(SETTLE_TIMEOUT, what, || async {
                    let stdout = executor
                        .active_entity_metadata(&held_worker)
                        .await
                        .and_then(|active| active.tool_operations.operations.into_iter().next())
                        .and_then(|operation| operation.stdout);
                    match stdout {
                        Some(stdout) if stdout.buffered_bytes == CAPACITY => Ok(Ok(stdout)),
                        other => Ok(Err(format!(
                            "buffered stdout bytes: {:?}",
                            other.map(|stdout| stdout.buffered_bytes)
                        ))),
                    }
                }),
            )
            .await??;
            assert_eq!(stdout.capacity_bytes, CAPACITY);
            assert_eq!(stdout.accepted_bytes, CAPACITY as u64);
            assert_eq!(stdout.delivered_bytes, 0);
            assert!(!stdout.terminal_selected);
        }
        executor.interrupt(&held_worker).await?;
        assert_no_active_tool_work(executor, &held_worker).await;
        executor.delete_worker(&held_worker).await?;
    }

    Ok(())
}

/// How the trapping tool of the isolation runner behaves.
enum TrapIsolationCase<'a> {
    /// The tool traps without allocating.
    Plain,
    /// The tool allocates before it traps.
    Allocating,
    /// The tool allocates while a co-resident agent holds most of the memory, so its growth
    /// admission fails with an owner `Out of memory` error before the tool traps.
    AllocatingUnderPressure {
        large_dynamic_memory: &'a PrecompiledComponent,
    },
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn rust_tool_trap_isolated_with_partial_effects_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_tool_trap_isolation_case(
        last_unique_id,
        deps,
        provider,
        caller,
        TrapIsolationCase::Plain,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn allocating_tool_trap_isolated_with_partial_effects_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_tool_trap_isolation_case(
        last_unique_id,
        deps,
        provider,
        caller,
        TrapIsolationCase::Allocating,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn allocating_tool_trap_reacquires_memory_after_capacity_out_of_memory(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_tool_trap_isolation_case(
        last_unique_id,
        deps,
        provider,
        caller,
        TrapIsolationCase::AllocatingUnderPressure {
            large_dynamic_memory,
        },
    )
    .await
}

async fn run_tool_trap_isolation_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    case: TrapIsolationCase<'_>,
) -> anyhow::Result<()> {
    let allocation = !matches!(case, TrapIsolationCase::Plain);
    let pressure = matches!(case, TrapIsolationCase::AllocatingUnderPressure { .. });
    let out_of_memory = |entry: &PublicOplogEntry| {
        matches!(entry, PublicOplogEntry::Error(error)
            if error.error == AgentError::OutOfMemory.message())
    };
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.memory.system_memory_override = Some(64 * 1024 * 1024);
            config.memory.worker_memory_ratio = 1.0;
            config.memory.component_size_coefficient = 0.0;
            config.retry = fast_retry(2);
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let mut probe = support::ProbeEffectServer::start().await?;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, "rust-trap");
    let mut env = probe.env();
    if allocation {
        env.insert("TOOL_TRAP_ALLOCATION".to_string(), "1".to_string());
    }
    let worker_id = executor
        .start_agent_with(&fixture.caller.id, agent_id.clone(), env, Vec::new())
        .await?;
    let victim = if let TrapIsolationCase::AllocatingUnderPressure {
        large_dynamic_memory,
    } = case
    {
        let component = executor
            .component_dep(
                &fixture.context.default_environment_id,
                large_dynamic_memory,
            )
            .store()
            .await?;
        let agent = agent_key!("LargeDynamicMemoryAgent", "tool-reacquire-victim");
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let work = executor.spawn_invoke_and_await(
            &component,
            &agent,
            "run_with_memory_and_work",
            data_value!(30u64, 60_000u64),
        );
        let what = "the victim to require 30 MiB";
        within(
            VICTIM_GROWTH_TIMEOUT,
            what,
            spin_until(VICTIM_GROWTH_TIMEOUT, what, || async {
                let bytes = executor
                    .worker_memory_requirement(&worker)
                    .await
                    .unwrap_or(0);
                if bytes >= 30 * 1024 * 1024 {
                    Ok(Ok(()))
                } else {
                    Ok(Err(format!("victim memory requirement: {bytes}")))
                }
            }),
        )
        .await??;
        assert!(executor.worker_eviction_class(&worker).await.is_none());
        let owner_bytes = executor.worker_memory_requirement(&worker_id).await?;
        let victim_bytes = executor.worker_memory_requirement(&worker).await?;
        assert!(owner_bytes + victim_bytes <= 64 * 1024 * 1024);
        assert!(owner_bytes + 40 * 1024 * 1024 <= 64 * 1024 * 1024);
        assert!(owner_bytes + victim_bytes + 40 * 1024 * 1024 > 64 * 1024 * 1024);
        Some((worker, work))
    } else {
        None
    };
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent_id,
        "permanent_tool_trap_isolation",
        data_value!(),
    );
    tokio::pin!(invocation);
    if let Some((victim, work)) = victim {
        let what = "an owner `Out of memory` error";
        tokio::select! {
            result = &mut invocation => panic!("tool finished before capacity OOM: {result:?}"),
            failure = within(CALL_TIMEOUT, what, poll_until(
                CALL_TIMEOUT,
                OPLOG_POLL_INTERVAL,
                what,
                || async {
                    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                    if oplog.count_of(out_of_memory) > 0 {
                        Ok(Ok(()))
                    } else {
                        Ok(Err("no `Out of memory` error yet".to_string()))
                    }
                },
            )) => { failure??; }
        }
        // The running co-resident cannot be evicted. Release it only after real growth
        // admission has trapped, so the owner must reconstruct and reacquire permits.
        executor.interrupt(&victim).await?;
        assert!(work.await?.is_err());
    }
    let result: Vec<String> = invocation.await?.into_typed()?;
    assert_eq!(result.len(), 5);
    assert_eq!(result[0], "partial-state");
    assert!(result[1].contains("Failed"), "{result:?}");
    assert!(result[1].contains("unreachable"), "{result:?}");
    assert!(result[2].starts_with("Rpc(RemoteInternal("), "{result:?}");
    assert_eq!(result[3], "partial-state");
    assert_eq!(result[4], "healthy");
    assert_eq!(
        probe.effects.recv().await.as_deref(),
        Some("permanent-tool-trap")
    );

    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let terminals = before
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) => params.response.as_ref(),
            _ => None,
        })
        .filter_map(|response| PublicToolOperationTerminal::from_value(response.value()).ok())
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 2, "both same-tool operations settle");
    assert_eq!(
        terminals[0].body_execution,
        SerializableEntityBodyExecution::Trapped
    );
    assert!(matches!(
        &terminals[0].result,
        Err(SerializableToolRpcError::RemoteInternalError(details))
            if details.contains("unreachable")
    ));
    assert_eq!(
        terminals[1].body_execution,
        SerializableEntityBodyExecution::Executed
    );
    assert!(terminals[1].result.is_ok());
    let recovery_errors = before.count_of(out_of_memory);
    assert_eq!(recovery_errors, usize::from(pressure), "{before:#?}");
    assert_eq!(
        before.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        recovery_errors
    );

    executor.simulated_crash(&worker_id).await?;
    let fresh: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "collect_capable",
            data_value!("/fresh-after-reconstruction", b"fresh".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_eq!(fresh.completion, "ok");
    assert_eq!(fresh.output, b"fresh");
    assert_eq!(
        executor
            .get_file_contents(
                &worker_id,
                if allocation {
                    "/allocation-permanent-trap-state"
                } else {
                    "/permanent-trap-state"
                }
            )
            .await?,
        b"partial-state".to_vec()
    );
    assert!(
        probe.effects.try_recv().is_err(),
        "completed HTTP effect repeated during replay"
    );
    let repeated: Vec<String> = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "permanent_tool_trap_isolation",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(repeated, result);
    assert_eq!(
        probe.effects.recv().await.as_deref(),
        Some("permanent-tool-trap")
    );
    assert!(
        probe.effects.try_recv().is_err(),
        "fresh body executes one HTTP effect"
    );
    let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let replayed_terminals = after
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) => params.response.as_ref(),
            _ => None,
        })
        .filter_map(|response| PublicToolOperationTerminal::from_value(response.value()).ok())
        .collect::<Vec<_>>();
    assert_eq!(
        replayed_terminals.len(),
        5,
        "replay must not append duplicate terminals"
    );
    assert_eq!(&replayed_terminals[..2], terminals.as_slice());
    assert_eq!(
        after.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        recovery_errors
    );
    if let Some(active) = executor.active_entity_metadata(&worker_id).await {
        assert!(active.tool_operations.operations.is_empty());
    }
    drop(probe);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn guest_trap_preserves_a_blocked_same_tool_sibling_and_drains_cleanup(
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
        TestExecutorOverrides::configured(|config| config.retry = fast_retry(1)),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    // Observe Store context destruction without re-entering a poisoned guest event loop.
    let healthy_agent = agent_key!(CALLER_AGENT_TYPE, "settlement-eof-control");
    let healthy_worker = executor
        .start_agent(&fixture.caller.id, healthy_agent.clone())
        .await?;
    let mut healthy_probe = executor.probe_entity_store_disposal(&healthy_worker.agent_id);
    let healthy: StreamEvidence = executor
        .invoke_and_await_agent(
            &fixture.caller,
            &healthy_agent,
            "marker_before_eof",
            data_value!(b"first".to_vec(), b"second".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&healthy, b"marker:firstsecond", 2, 11);
    let healthy_start = within(
        SETTLE_TIMEOUT,
        "the healthy Store context destruction",
        healthy_probe.recv(),
    )
    .await?
    .expect("healthy Store context destruction receipt");
    let healthy_oplog = executor
        .get_oplog(&healthy_worker, OplogIndex::INITIAL)
        .await?;
    assert!(healthy_oplog.iter().any(|entry| {
        entry.oplog_index == healthy_start && is_start_of(&entry.entry, ENTITY_INVOKE_FN)
    }));
    assert!(!healthy_oplog.call(healthy_start).ends.is_empty());
    eprintln!("EOF control Start {healthy_start}: Store context destroyed");

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "trap-with-blocked-sibling");
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let mut disposal_probe = executor.probe_entity_store_disposal(&worker_id.agent_id);
    report_active_on_timeout(
        executor,
        &worker_id,
        "guest trap draining its blocked sibling",
        executor.invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "trap_with_blocked_sibling",
            data_value!(),
        ),
    )
    .await?;

    // Both bodies settle before the owner returns.
    let mut destroyed = Vec::new();
    for _ in 0..2 {
        let start = disposal_probe
            .try_recv()
            .expect("entity Store context must be destroyed before owner completion is returned");
        eprintln!("trap scenario Start {start}: Store context destroyed before owner completion");
        destroyed.push(start);
    }
    destroyed.sort();
    assert!(
        disposal_probe.try_recv().is_err(),
        "duplicate Store receipt"
    );

    let what = "guest-trap owner cleanup";
    within(
        SETTLE_TIMEOUT,
        what,
        spin_until(SETTLE_TIMEOUT, what, || async {
            let active = executor.active_entity_metadata(&worker_id).await;
            if active.as_ref().is_none_or(|active| {
                active.tool_operations.operations.is_empty()
                    && active.lane.active_invocation_count == 0
                    && active.slots.iter().all(|slot| slot.invocations.is_empty())
            }) {
                Ok(Ok(()))
            } else {
                Ok(Err(format!("active metadata: {active:#?}")))
            }
        }),
    )
    .await??;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("failed invocation has an AgentInvocationStarted entry");
    let entity_starts = entity_starts_of_invocation(&oplog, invocation_start);
    assert_eq!(
        entity_starts.len(),
        2,
        "the trapped operation and its already-running blocked sibling must both be durable"
    );
    OplogRules::of(&oplog)
        .calls(Calls::at(&entity_starts))
        .each_has(Terminals::none().cancelled_only())
        .count("End of a sibling entity Start", Count::exactly(2), {
            let entity_starts = entity_starts.clone();
            move |entry| {
                matches!(entry, PublicOplogEntry::End(end)
                    if entity_starts.contains(&end.start_index))
            }
        })
        .check();
    assert_eq!(destroyed, entity_starts);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| {
                entry.oplog_index > invocation_start
                    && matches!(entry.entry, PublicOplogEntry::Error(_))
            })
            .count(),
        0,
        "isolated guest failure is not an owner error"
    );

    Ok(())
}

async fn run_isolated_trap_sibling_lifecycle_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    lifecycle: &str,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| config.retry = fast_retry(1)),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, format!("trap-{lifecycle}"));
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);
    within(
        SETTLE_TIMEOUT,
        format!("the {lifecycle} waiter to wake after the isolated tool trap"),
        executor.invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "trap_with_sibling_lifecycle",
            data_value!(lifecycle),
        ),
    )
    .await??;

    let mut destroyed = Vec::new();
    for _ in 0..2 {
        destroyed.push(
            disposals
                .try_recv()
                .expect("both sibling Stores are destroyed before owner completion"),
        );
    }
    destroyed.sort();
    assert!(disposals.try_recv().is_err());
    assert_no_active_tool_work(executor, &worker_id).await;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("failed invocation has an AgentInvocationStarted entry");
    let entity_starts = entity_starts_of_invocation(&oplog, invocation_start);
    assert_eq!(
        entity_starts.len(),
        2,
        "the sibling and trap are both admitted"
    );
    let mut sorted_starts = entity_starts.clone();
    sorted_starts.sort();
    assert_eq!(destroyed, sorted_starts);
    OplogRules::of(&oplog)
        .calls(Calls::at(&entity_starts))
        .each_has(Terminals::none().cancelled_only())
        .count("End of a sibling entity Start", Count::exactly(2), {
            let entity_starts = entity_starts.clone();
            move |entry| {
                matches!(entry, PublicOplogEntry::End(end)
                    if entity_starts.contains(&end.start_index))
            }
        })
        .check();
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| {
                entry.oplog_index > invocation_start
                    && matches!(entry.entry, PublicOplogEntry::Error(_))
            })
            .count(),
        0
    );

    let settled = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        entity_starts_of_invocation(&settled, invocation_start).len(),
        2,
        "settlement must not dispatch duplicate bodies"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn guest_trap_preserves_a_detached_same_tool_sibling(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_isolated_trap_sibling_lifecycle_case(
        last_unique_id,
        deps,
        provider,
        caller,
        "detached-child",
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn guest_trap_preserves_an_observed_same_tool_sibling_future(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    run_isolated_trap_sibling_lifecycle_case(
        last_unique_id,
        deps,
        provider,
        caller,
        "observed-future",
    )
    .await
}

/// The owner drops an HTTP send, whose transmission result it still reads, and traps at once. Its
/// Store is polled again to settle the open tool call. The result of the dropped send must not
/// enter the trapped guest: the invocation fails with the owner's own trap, and the tool settles.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn an_owner_trap_after_a_dropped_http_send_settles_its_open_tool(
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
        TestExecutorOverrides::configured(|config| config.retry = fast_retry(1)),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;
    // The listener never accepts, so the send stays open until the guest drops it.
    let silent_peer = tokio::net::TcpListener::bind("127.0.0.1:0").await?;

    let agent_id = agent_key!(CALLER_AGENT_TYPE, "trap-after-dropped-http-send");
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let error = within(
        SETTLE_TIMEOUT,
        "the owner's trap to settle its open tool",
        executor.invoke_and_await_agent(
            &fixture.caller,
            &agent_id,
            "trap_after_dropped_http_send",
            data_value!(silent_peer.local_addr()?.port()),
        ),
    )
    .await?
    .expect_err("the owner traps");
    // A guest panic has no typed cause, only its message.
    assert!(
        format!("{error:#}").contains("trap after the dropped send"),
        "the owner must fail with its own trap: {error:#}"
    );
    assert_no_active_tool_work(executor, &worker_id).await;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let sends = oplog.starts_of("http::client::send");
    assert_eq!(sends.len(), 1, "{}", oplog.describe());
    OplogRules::of(&oplog)
        .calls(Calls::named("http::client::send"))
        .each_has(Terminals::exactly(1).cancelled_only())
        .check();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn detached_and_fire_and_forget_traps_settle_without_failing_the_owner(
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
        TestExecutorOverrides::configured(|config| config.retry = fast_retry(1)),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());

    for (name, method) in [
        ("trap-with-waiter", "collect"),
        ("trap-after-result-drop", "drop_trapping_result"),
        ("trap-fire-and-forget", "fire_and_forget_trap"),
    ] {
        assert_detached_trap_settles(&fixture, name, method).await?;
    }

    Ok(())
}

/// Runs `method` on a new caller agent `name`, whose tool traps without a waiter that fails, and
/// checks that the trap settles as one trapped entity terminal and does not fail the owner.
async fn assert_detached_trap_settles(
    fixture: &RustProviderFixture,
    name: &str,
    method: &str,
) -> anyhow::Result<()> {
    let executor = &fixture.executor;
    let agent_id = agent_key!(CALLER_AGENT_TYPE, name);
    let worker_id = executor
        .start_agent(&fixture.caller.id, agent_id.clone())
        .await?;
    let params = if method == "collect" {
        data_value!("trap", Vec::<u8>::new(), 1_u32)
    } else {
        data_value!()
    };
    executor
        .invoke_and_await_agent(&fixture.caller, &agent_id, method, params)
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("failed invocation has an AgentInvocationStarted entry");
    assert!(
        oplog.iter().any(|entry| {
            entry.oplog_index > invocation_start
                && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
        }),
        "{method} must finish despite a detached tool trap"
    );
    let entity_starts = entity_starts_of_invocation(&oplog, invocation_start);
    assert_eq!(
        entity_starts.len(),
        1,
        "{method} must retain exactly one accepted entity Start"
    );
    let responses = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(params) if entity_starts.contains(&params.start_index) => {
                params.response.as_ref()
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), 1, "{method} has exactly one terminal");
    let terminal = PublicToolOperationTerminal::from_value(responses[0].value())?;
    assert_eq!(
        terminal.body_execution,
        SerializableEntityBodyExecution::Trapped
    );
    assert!(matches!(
        terminal.result,
        Err(SerializableToolRpcError::RemoteInternalError(_))
    ));
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| {
                entry.oplog_index > invocation_start
                    && matches!(entry.entry, PublicOplogEntry::Error(_))
            })
            .count(),
        0,
        "{method} must not fail the owner"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn piped_unread_tool_output_reconstructs_before_downstream_reads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    unread_stdin_reconstruction_case(
        last_unique_id,
        deps,
        provider,
        caller,
        UnreadStdinCase::Piped { cancel_read: false },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn piped_unread_tool_output_reconstructs_after_a_cancelled_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    unread_stdin_reconstruction_case(
        last_unique_id,
        deps,
        provider,
        caller,
        UnreadStdinCase::Piped { cancel_read: true },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn direct_unread_stdin_reconstructs_before_downstream_reads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    unread_stdin_reconstruction_case(
        last_unique_id,
        deps,
        provider,
        caller,
        UnreadStdinCase::Direct,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn failed_direct_stdin_receipt_interrupts_primary_after_acknowledgment_drop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    failed_stdin_receipt_case(last_unique_id, deps, provider, caller, false).await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn failed_direct_stdin_receipt_waits_for_owner_failure_election(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    failed_stdin_receipt_case(last_unique_id, deps, provider, caller, true).await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn direct_stdin_waits_keep_identity_under_reversed_replay_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    direct_stdin_reversed_replay_admission(last_unique_id, deps, caller, StdinAdmissionCase::Waits)
        .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn direct_stdin_writes_keep_identity_under_reversed_replay_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    direct_stdin_reversed_replay_admission(last_unique_id, deps, caller, StdinAdmissionCase::Writes)
        .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn identical_stdin_writes_keep_identity_under_reversed_replay_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    direct_stdin_reversed_replay_admission(
        last_unique_id,
        deps,
        caller,
        StdinAdmissionCase::IdenticalWrites,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn identical_stdin_waits_keep_identity_under_reversed_replay_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    direct_stdin_reversed_replay_admission(
        last_unique_id,
        deps,
        caller,
        StdinAdmissionCase::IdenticalWaits,
    )
    .await
}

#[derive(Clone, Copy)]
enum StdinAdmissionCase {
    Waits,
    Writes,
    IdenticalWrites,
    IdenticalWaits,
}

impl StdinAdmissionCase {
    /// The caller method that the case runs.
    fn method_name(self) -> &'static str {
        match self {
            Self::IdenticalWaits => "identical_stdin_wait_order",
            Self::IdenticalWrites => "identical_stdin_write_order",
            Self::Writes => "direct_stdin_write_order",
            Self::Waits => "direct_stdin_wait_order",
        }
    }

    /// Whether the live run holds the delivery of the first stdin write.
    fn gates_live_write(self) -> bool {
        matches!(self, Self::Writes | Self::IdenticalWrites)
    }

    /// The replay admission that the first operation of the case passes.
    fn first_wait_key(self) -> &'static str {
        if self.gates_live_write() {
            "tool-stdin-writer::write"
        } else {
            "tool-stdin-closed::wait"
        }
    }

    /// The replay admission that finishes the stdin of the case.
    fn first_finish_key(self) -> &'static str {
        match self {
            Self::IdenticalWrites | Self::IdenticalWaits => "http::client::send",
            Self::Writes => "tool-stdin-writer::fail",
            Self::Waits => "tool-stdin-writer::finish",
        }
    }
}

async fn direct_stdin_reversed_replay_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    case: StdinAdmissionCase,
) -> anyhow::Result<()> {
    let identical = matches!(case, StdinAdmissionCase::IdenticalWrites);
    let same_watcher = matches!(case, StdinAdmissionCase::IdenticalWaits);
    let writes = case.gates_live_write();
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.retry.max_attempts = 0;
            config.limits.max_tool_attachment_bytes = 64;
        }),
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "stdin-wait-order");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let mut live_write = case.gates_live_write().then(|| {
        executor.gate_next_replay_access_admission(
            &worker.agent_id,
            "tool-stdin-writer::write",
            ReplayAdmissionStage::AfterToolOutputAccepted,
        )
    });
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        case.method_name(),
        data_value!(),
    );
    let synchronize = async {
        if let Some(gate) = &mut live_write {
            drive_live_writes(&executor, &worker, &mut checkpoints, gate, identical).await?;
        }
        if same_watcher {
            let started = reach_awaiting_promise(
                &mut checkpoints,
                &executor,
                &worker.agent_id,
                "same-watcher-started",
            )
            .await?;
            executor
                .complete_promise_at(&worker, started.oplog_index)
                .await?;
        }
        let checkpoint = reach_awaiting_promise(
            &mut checkpoints,
            &executor,
            &worker.agent_id,
            "direct-stdin-waits-done",
        )
        .await?;
        if identical {
            live_write
                .take()
                .expect("first write delivery gate")
                .release();
        }
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let mut waits: Vec<_> = entries
            .starts_of(TOOL_STDIN_CLOSED_WAIT_FN)
            .into_iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) => Some((
                    start.invocation_id.expect("wait invocation identity"),
                    entry.oplog_index,
                )),
                _ => None,
            })
            .collect();
        // Import initiation order is stable; concurrent Start append order is not.
        waits.sort_by_key(|(invocation_id, _)| *invocation_id);
        let waits: Vec<_> = waits.into_iter().map(|(_, index)| index).collect();
        assert_eq!(waits.len(), if identical { 0 } else { 2 });
        if same_watcher {
            assert!(
                !entries.call(waits[0]).cancellations.is_empty(),
                "first wait must be cancelled before closing stdin"
            );
            assert!(
                !entries.call(waits[1]).deliveries.is_empty(),
                "second wait must receive the close cause"
            );
        } else if !identical {
            let first_cause = entries
                .call(waits[0])
                .ends
                .first()
                .map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => {
                        HostResponseToolAttachmentClosed::from_value(
                            end.response.as_ref().expect("wait response").value(),
                        )
                        .expect("decode wait response")
                        .cause
                    }
                    _ => unreachable!("CallRecord::ends holds only End entries"),
                })
                .expect("first wait End");
            assert_eq!(first_cause, ByteStreamCloseCause::Finished);
        }
        crash_with_reversed_admission(&executor, &worker, case, &checkpoint).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, ()) = tokio::try_join!(invocation, synchronize)?;
    assert_eq!(
        result.into_typed::<Vec<String>>()?,
        if same_watcher || identical {
            vec!["ByteStreamCloseCause::Finished"]
        } else {
            vec![
                "ByteStreamCloseCause::Finished",
                "ByteStreamCloseCause::Failed(ByteStreamFailure::Failed(\"stream producer failed\"))",
            ]
        }
    );
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        entries.starts_of(TOOL_STDIN_CLOSED_WAIT_FN).len(),
        if identical { 1 } else { 2 }
    );
    if writes {
        assert_eq!(entries.starts_of(TOOL_STDIN_WRITE_FN).len(), 2);
    }
    if identical {
        let write_starts: Vec<_> = entries
            .starts_of(TOOL_STDIN_WRITE_FN)
            .into_iter()
            .map(|entry| entry.oplog_index)
            .collect();
        // The checkpoint admits the second write only after the first has its End.
        assert!(!entries.call(write_starts[0]).discards.is_empty());
        assert!(!entries.call(write_starts[1]).deliveries.is_empty());
    }
    drop(checkpoints);
    executor.delete_worker(&worker).await?;
    Ok(())
}

/// Lets the live stdin writes of a write case proceed: waits for the held delivery of the first
/// write, completes the promise after its acceptance and, unless both writes are identical, the
/// promise after the second write, and then releases the delivery.
async fn drive_live_writes(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    checkpoints: &mut PromiseCheckpointServer,
    gate: &mut ReplayAdmissionGateHandle,
    identical: bool,
) -> anyhow::Result<()> {
    within(
        SETTLE_TIMEOUT,
        "the first stdin write delivery gate",
        gate.entered(),
    )
    .await?;
    let first = reach_awaiting_promise(
        checkpoints,
        executor,
        &worker.agent_id,
        "first-stdin-write-accepted",
    )
    .await?;
    executor
        .complete_promise_at(worker, first.oplog_index)
        .await?;
    if !identical {
        let second = reach_awaiting_promise(
            checkpoints,
            executor,
            &worker.agent_id,
            "second-stdin-write-done",
        )
        .await?;
        executor
            .complete_promise_at(worker, second.oplog_index)
            .await?;
        gate.release();
    }
    Ok(())
}

/// Crashes the agent with the replay admission of its first stdin operation held, lets the
/// operation that finishes the stdin complete first, then releases both and completes the promise
/// of `checkpoint`.
async fn crash_with_reversed_admission(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    case: StdinAdmissionCase,
    checkpoint: &PromiseCheckpoint,
) -> anyhow::Result<()> {
    let loads = executor.instance_load_count(&worker.agent_id);
    let mut first_wait = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        case.first_wait_key(),
        ReplayAdmissionStage::BeforeScope,
    );
    let mut first_finish = executor.gate_next_replay_access_admission(
        &worker.agent_id,
        case.first_finish_key(),
        ReplayAdmissionStage::BeforeScope,
    );
    executor.simulated_crash(worker).await?;
    within(
        SETTLE_TIMEOUT,
        "the replay admission of the first stdin operation",
        first_wait.entered(),
    )
    .await?;
    within(
        SETTLE_TIMEOUT,
        "the replay admission of the stdin finish",
        first_finish.entered(),
    )
    .await?;
    if matches!(
        case,
        StdinAdmissionCase::IdenticalWaits | StdinAdmissionCase::IdenticalWrites
    ) {
        let mut completed = executor.gate_next_replay_access_admission(
            &worker.agent_id,
            "http::client::send",
            ReplayAdmissionStage::BeforeScope,
        );
        first_finish.release();
        within(
            SETTLE_TIMEOUT,
            "the replay admission of the completing HTTP send",
            completed.entered(),
        )
        .await?;
        first_finish = completed;
    }
    // The second operation must complete while the first cannot claim its Start.
    assert!(executor.instance_load_count(&worker.agent_id) > loads);
    first_finish.release();
    first_wait.release();
    executor
        .complete_promise_at(worker, checkpoint.oplog_index)
        .await?;
    Ok(())
}

/// The executor, caller agent and promise checkpoints of an unread stdin case.
struct StdinRecoveryFixture {
    fixture: RustProviderFixture,
    checkpoints: PromiseCheckpointServer,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
}

/// Starts the Rust provider fixture with a tool attachment capacity of
/// [`UNREAD_STDIN_CAPACITY`] and no retries, deploys the provider, and starts the `piped-unread`
/// caller agent with the provider's and the caller's promise checkpoints.
async fn start_stdin_recovery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
) -> anyhow::Result<StdinRecoveryFixture> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.limits.max_tool_attachment_bytes = UNREAD_STDIN_CAPACITY as usize;
            config.retry.max_attempts = 0;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "piped-unread");
    let worker = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain(checkpoints.agent_env("CALLER"))
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    Ok(StdinRecoveryFixture {
        fixture,
        checkpoints,
        agent,
        worker,
    })
}

/// Fails the persistence of a direct stdin write's `End` after the caller dropped the write's
/// acknowledgment (or, `without_tool`, while the owner's failure election is held), and checks
/// that the primary fails and that the write has no terminal and no acknowledgment.
async fn failed_stdin_receipt_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    without_tool: bool,
) -> anyhow::Result<()> {
    let StdinRecoveryFixture {
        fixture,
        mut checkpoints,
        agent,
        worker,
    } = start_stdin_recovery(last_unique_id, deps, provider, caller).await?;
    let executor = &fixture.executor;
    let (entered, release) = executor.gate_next_oplog_function_end(
        &worker.agent_id,
        HostFunctionName::GolemToolStdinWrite,
        true,
    );
    let mut election_gate = without_tool.then(|| {
        executor.gate_next_replay_access_admission(
            &worker.agent_id,
            "tool-stdin-writer::write",
            ReplayAdmissionStage::BeforeToolAttachmentFailureElection,
        )
    });
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent,
        if without_tool {
            "fail_direct_stdin_without_tool"
        } else {
            "drop_direct_stdin_write_and_spin"
        },
        data_value!(),
    );
    let synchronize = async {
        if without_tool {
            within(SETTLE_TIMEOUT, "the failed stdin write End", entered).await??;
            release.send(()).expect("failure receipt is retained");
            return Ok(());
        }
        let mut before = None;
        for _ in 0..2 {
            let checkpoint = within(SETTLE_TIMEOUT, "a promise checkpoint", checkpoints.recv())
                .await?
                .expect("promise checkpoint server stopped");
            wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &checkpoint).await?;
            if checkpoint.name == "direct-stdin-before-drop" {
                before = Some(checkpoint);
            } else {
                assert_eq!(checkpoint.name, "piped-sink-before-read");
            }
        }
        within(SETTLE_TIMEOUT, "the failed stdin write End", entered).await??;
        executor
            .complete_promise_at(&worker, before.expect("caller checkpoint").oplog_index)
            .await?;
        let what = "the `direct-stdin-write-dropped` log";
        within(
            SETTLE_TIMEOUT,
            what,
            spin_until(SETTLE_TIMEOUT, what, || async {
                let entries = executor.committed_oplog(&worker).await?;
                if entries.iter().any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::Log(log) if log.message.contains("direct-stdin-write-dropped")
                )) {
                    Ok(Ok(()))
                } else {
                    Ok(Err("no `direct-stdin-write-dropped` log yet".to_string()))
                }
            }),
        )
        .await??;
        release
            .send(())
            .expect("failed receipt remains owned after acknowledgment drop");
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(invocation);
    tokio::select! {
        result = invocation.as_mut() => panic!("invocation settled before receipt failure: {result:?}"),
        result = synchronize => result?,
    }
    if let Some(gate) = &mut election_gate {
        tokio::select! {
            result = invocation.as_mut() => panic!("invocation settled before failure election: {result:?}"),
            result = within(SETTLE_TIMEOUT, "the owner failure election", gate.entered()) => result?,
        }
        assert_pending_for(
            &mut invocation.as_mut(),
            ELECTION_PENDING_WINDOW,
            "failed receipt must not bypass pending owner failure election",
        )
        .await;
        election_gate.take().unwrap().release();
    }
    let error = within(SETTLE_TIMEOUT, "the primary to fail", invocation.as_mut())
        .await?
        .expect_err("failed stdin persistence must fail the primary");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::Unknown(details),
            ..
        } if details.contains("injected End append failure"),
        "the primary fails with the injected End append failure"
    );
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let write = entries
        .first_index_of(|entry| is_start_of(entry, TOOL_STDIN_WRITE_FN))
        .expect("stdin write Start");
    let write_call = entries.call(write);
    assert!(
        write_call.ends.is_empty()
            && write_call.cancellations.is_empty()
            && write_call.deliveries.is_empty()
            && write_call.discards.is_empty(),
        "failed acceptance must not publish a terminal or acknowledgment"
    );
    if let Some(active) = executor.active_entity_metadata(&worker).await {
        assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
    }
    drop(checkpoints);
    executor.delete_worker(&worker).await?;
    Ok(())
}

/// Where the unread chunks of a reconstruction case come from.
enum UnreadStdinCase {
    /// A source tool's output piped into a sink tool's stdin; `cancel_read` cancels one guest
    /// read of the source output first.
    Piped { cancel_read: bool },
    /// Chunks that the caller writes to a tool's stdin itself.
    Direct,
}

/// Holds three accepted chunks unread at a capacity of one chunk, crashes the agent, and checks
/// that reconstruction regenerates the chunks before the sink reads them, and that completed
/// replay after a restart reuses every read observation.
async fn unread_stdin_reconstruction_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    case: UnreadStdinCase,
) -> anyhow::Result<()> {
    let direct = matches!(case, UnreadStdinCase::Direct);
    let cancel_read = matches!(case, UnreadStdinCase::Piped { cancel_read: true });
    let StdinRecoveryFixture {
        mut fixture,
        mut checkpoints,
        agent,
        worker,
    } = start_stdin_recovery(last_unique_id, deps, provider, caller).await?;
    let write_function = if direct {
        TOOL_STDIN_WRITE_FN
    } else {
        TOOL_OUTPUT_WRITE_FN
    };
    let executor = &fixture.executor;
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent,
        if direct {
            "recover_direct_stdin"
        } else {
            "recover_piped_unread_output"
        },
        if direct {
            data_value!()
        } else {
            data_value!(UNREAD_STDIN_CAPACITY, cancel_read)
        },
    );
    let synchronize = async {
        if cancel_read {
            let checkpoint = reach_awaiting_promise(
                &mut checkpoints,
                executor,
                &worker.agent_id,
                "piped-before-cancel",
            )
            .await?;
            let what = "the delivery of the first source output write";
            within(
                SETTLE_TIMEOUT,
                what,
                spin_until(SETTLE_TIMEOUT, what, || async {
                    let entries = executor.committed_oplog(&worker).await?;
                    let delivered = entries
                        .first_index_of(|entry| is_start_of(entry, write_function))
                        .is_some_and(|write| !entries.call(write).deliveries.is_empty());
                    if delivered {
                        Ok(Ok(()))
                    } else {
                        Ok(Err("the first write is not delivered".to_string()))
                    }
                }),
            )
            .await??;
            executor
                .complete_promise_at(&worker, checkpoint.oplog_index)
                .await?;
        }
        let mut held = Vec::new();
        for _ in 0..2 {
            let checkpoint = within(SETTLE_TIMEOUT, "a promise checkpoint", checkpoints.recv())
                .await?
                .expect("promise checkpoint server stopped");
            wait_for_promise_checkpoint_to_await(executor, &worker.agent_id, &checkpoint).await?;
            held.push(checkpoint);
        }
        held.sort_by(|left, right| left.name.cmp(&right.name));
        let expected_checkpoints = if direct {
            ["direct-stdin-accepted", "piped-sink-before-read"]
        } else {
            ["piped-sink-before-read", "piped-source-three-accepted"]
        };
        assert_eq!(
            [held[0].name.as_str(), held[1].name.as_str()],
            expected_checkpoints
        );
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let writes: Vec<_> = entries
            .starts_of(write_function)
            .into_iter()
            .map(|entry| entry.oplog_index)
            .collect();
        assert_eq!(
            writes.len(),
            3,
            "three chunks accepted before the sink reads"
        );
        for start in &writes {
            assert!(!entries.call(*start).deliveries.is_empty());
        }
        let loads = executor.instance_load_count(&worker.agent_id);
        let mut regeneration = executor.gate_next_replay_access_admission(
            &worker.agent_id,
            if direct {
                "tool-stdin-writer::write"
            } else {
                "tool-output-writer::write"
            },
            ReplayAdmissionStage::BeforeScope,
        );
        executor.simulated_crash(&worker).await?;
        within(
            SETTLE_TIMEOUT,
            "the replay admission of the regenerated write",
            regeneration.entered(),
        )
        .await?;
        assert!(executor.instance_load_count(&worker.agent_id) > loads);
        regeneration.release();
        let what = "the owner replay to go live";
        within(
            SETTLE_TIMEOUT,
            what,
            spin_until(SETTLE_TIMEOUT, what, || async {
                if executor.owner_replay_is_live(&worker).await? {
                    Ok(Ok(()))
                } else {
                    Ok(Err("the owner replay is not live".to_string()))
                }
            }),
        )
        .await??;
        // Both promises remain unresolved while reconstruction reaches the live frontier.
        for checkpoint in held {
            executor
                .complete_promise_at(&worker, checkpoint.oplog_index)
                .await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let (result, ()) = tokio::try_join!(invocation, synchronize)?;
    drop(checkpoints);
    let output: Vec<u8> = result.into_typed()?;
    let lengths = if direct {
        [11, 19, 34]
    } else {
        [UNREAD_STDIN_CAPACITY as usize; 3]
    };
    let expected: Vec<u8> = [0x13, 0xa7, 0x42]
        .into_iter()
        .zip(lengths)
        .flat_map(|(byte, length)| std::iter::repeat_n(byte, length))
        .collect();
    assert_eq!(output, expected);
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    if direct {
        let stdin_reads = tool_attachment_reads(&entries)
            .into_iter()
            .filter(|read| read.observation.attachment.slot == ToolAttachmentSlot::Stdin)
            .collect::<Vec<_>>();
        assert_eq!(stdin_reads.len(), 4, "three tool stdin chunks and EOF");
        for (ordinal, read) in stdin_reads.iter().enumerate() {
            assert_eq!(read.observation.ordinal, ordinal as u64);
            assert!(matches!(
                read.observation.observation,
                StreamConsumerObservation::Guest {
                    parent_start_index: Some(_),
                    invocation: None,
                }
            ));
            assert_eq!(
                read.payload.as_deref(),
                match ordinal {
                    0 => Some(&expected[..11]),
                    1 => Some(&expected[11..30]),
                    2 => Some(&expected[30..]),
                    _ => None,
                }
            );
        }
    } else {
        let host_reads = tool_attachment_reads(&entries)
            .into_iter()
            .filter(|read| read.observation.observation == StreamConsumerObservation::Host)
            .collect::<Vec<_>>();
        assert_eq!(host_reads.len(), 4, "three pipe input chunks and EOF");
        for (ordinal, read) in host_reads.iter().enumerate() {
            assert_eq!(read.observation.ordinal, ordinal as u64);
            assert_eq!(
                read.observation.read_attempt_ordinal,
                ordinal as u64 + u64::from(cancel_read),
                "cancelled guest read consumes no value ordinal"
            );
            assert_eq!(
                read.payload.as_deref(),
                expected.chunks(UNREAD_STDIN_CAPACITY as usize).nth(ordinal),
            );
        }
    }
    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let executor = &fixture.executor;
    assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
    let _: String = executor
        .invoke_and_await_agent(&fixture.caller, &agent, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert!(executor.instance_load_count(&worker.agent_id) > 0);
    let replayed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let is_read =
        |entry: &PublicOplogEntry| matches!(entry, PublicOplogEntry::ToolAttachmentRead(_));
    assert_eq!(
        replayed.count_of(is_read),
        entries.count_of(is_read),
        "completed replay must reuse stdin and stdout observations"
    );
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        entries.count_of(|entry| {
            is_start_of(entry, TOOL_OUTPUT_WRITE_FN)
                || (direct && is_start_of(entry, write_function))
        }),
        6,
        "source and sink each write exactly three chunks"
    );
    executor.delete_worker(&worker).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn large_tool_output_reconstructs_with_one_chunk_capacity(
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
        TestExecutorOverrides::configured(|config| {
            config.limits.max_tool_attachment_bytes = 4096;
            config.retry.max_attempts = 0;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let agent = agent_key!(CALLER_AGENT_TYPE, "one-chunk-capacity");
    let worker = fixture
        .executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;
    let result: StreamEvidence = fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent,
            "collect",
            data_value!("large", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    assert_eq!(result.output, large_tool_output());
    assert_eq!(result.completion, "ok");
    assert!(!result.output_closed);

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    let executor = &fixture.executor;
    assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
    let _: String = executor
        .invoke_and_await_agent(&fixture.caller, &agent, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert!(executor.instance_load_count(&worker.agent_id) > 0);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.starts_of(TOOL_OUTPUT_WRITE_FN).len(),
        LARGE_OUTPUT_CHUNKS,
        "reconstruction must not append replacement output writes"
    );
    executor.delete_worker(&worker).await?;
    Ok(())
}

/// Guest read observations of a durable owner become durable with the next owner-oplog commit,
/// not with a commit of their own. Crashing while a large stream is being consumed must still
/// deliver every chunk exactly once, and each consumed byte must belong to exactly one original
/// read payload.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn large_tool_output_survives_crashes_while_it_is_consumed(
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
        TestExecutorOverrides::configured(|config| {
            config.limits.max_tool_attachment_bytes = 4096;
            config.retry.max_attempts = 0;
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "crash-while-consumed");
    let worker = executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent,
        "collect",
        data_value!("large", Vec::<u8>::new(), 1_u32),
    );
    tokio::pin!(invocation);
    let crashes = async {
        for chunks_before_crash in [16, 128, 320] {
            let checkpoint = reach_awaiting_promise(
                &mut checkpoints,
                executor,
                &worker.agent_id,
                &format!("large-output-consumed-{chunks_before_crash}"),
            )
            .await?;
            // The paused consumer leaves the producer in a write without an End.
            wait_for_start_without_end(executor, &worker, TOOL_OUTPUT_WRITE_FN).await?;
            executor.simulated_crash(&worker).await?;
            executor
                .complete_promise_at(&worker, checkpoint.oplog_index)
                .await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result = invocation.as_mut() => panic!("the stream finished before the last crash: {result:?}"),
        crashed = crashes => crashed?,
    }
    let result: StreamEvidence = within(
        RECOVERED_STREAM_TIMEOUT,
        "the large stream to finish after the last crash",
        invocation,
    )
    .await??
    .into_typed()?;
    let expected = large_tool_output();
    assert_eq!(result.output.len(), expected.len());
    assert!(
        result.output == expected,
        "every chunk is delivered once and in order"
    );
    assert_eq!(result.completion, "ok");

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.starts_of(TOOL_OUTPUT_WRITE_FN).len(),
        LARGE_OUTPUT_CHUNKS,
        "recovery must not append replacement output writes"
    );
    let mut consumed = Vec::new();
    for entry in &oplog {
        if let PublicOplogEntry::ToolAttachmentRead(read) = &entry.entry
            && let Some(bytes) = &read.payload
        {
            let observation =
                ToolAttachmentReadObservation::from_value(read.observation.value()).unwrap();
            assert!(observation.reobserves.is_none());
            if matches!(
                observation.attachment.slot,
                ToolAttachmentSlot::Stdout | ToolAttachmentSlot::Output
            ) {
                consumed.extend_from_slice(bytes);
            }
        }
    }
    assert_eq!(consumed.len(), expected.len());
    assert!(
        consumed == expected,
        "original read observations own exactly the consumed bytes"
    );
    executor.delete_worker(&worker).await?;
    Ok(())
}

/// A crash fences the owner, which selects `Cancelled` on every open attachment and wakes a
/// pending `tool-stdin-closed` wait inside a tool entity. That wait must stay incomplete rather
/// than record the fence's `Cancelled`: replayed, it would report an open stdin as closed and the
/// recovered caller would stop feeding it (GOL-1133).
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn tool_stdin_closed_wait_survives_a_crash_while_stdin_is_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const CHECKPOINT: &str = "nested-stdin-closed-wait-pending";

    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(|config| {
            config.retry.max_attempts = 0;
        })
        .with_agent_sockets(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let executor = &fixture.executor;
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent = agent_key!(CALLER_AGENT_TYPE, "crash-in-stdin-closed-wait");
    let worker = executor
        .start_agent_with(
            &fixture.caller.id,
            agent.clone(),
            checkpoints.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &fixture.caller,
        &agent,
        "collect",
        data_value!("nested-open-stdin-wait", Vec::<u8>::new(), 1_u32),
    );
    tokio::pin!(invocation);
    let crash = async {
        let held = checkpoints.reach(CHECKPOINT).await?;
        // Crash only inside the window: the entity's wait has a committed Start and no End.
        wait_for_start_without_end(executor, &worker, TOOL_STDIN_CLOSED_WAIT_FN).await?;
        executor.simulated_crash(&worker).await?;
        drop(held);
        // Replay reaches the checkpoint again; releasing it lets the recovered entity finish its
        // nested stdin.
        let recovered = checkpoints.reach(CHECKPOINT).await?;
        let _ = recovered.release();
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result = invocation.as_mut() => panic!("the call finished before the crash: {result:?}"),
        crashed = crash => crashed?,
    }
    let result: StreamEvidence = within(
        RECOVERED_STREAM_TIMEOUT,
        "the recovered call to finish",
        invocation,
    )
    .await??
    .into_typed()?;
    assert_eq!(
        String::from_utf8_lossy(&result.output),
        "ByteStreamCloseCause::Finished:marker:open-recovered",
        "the recovered wait reports the stdin's real close, not the owner fence's Cancelled"
    );
    assert_eq!(result.completion, "ok");
    executor.delete_worker(&worker).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn tool_output_retained_across_invocations_survives_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    retained_tool_output_reconstruction(last_unique_id, deps, provider, caller, false).await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn retained_tool_attachments_block_snapshot_until_released(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    retained_tool_output_reconstruction(last_unique_id, deps, provider, caller, true).await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn retained_tool_output_fork_survives_source_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    retained_tool_output_fork(
        last_unique_id,
        deps,
        provider,
        caller,
        false,
        ConsumeRoutes {
            before_fork: None,
            after_fork: None,
        },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn reverted_tool_output_reobserves_after_fork_and_source_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    retained_tool_output_fork(
        last_unique_id,
        deps,
        provider,
        caller,
        true,
        ConsumeRoutes {
            before_fork: None,
            after_fork: None,
        },
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn reverted_tool_output_routing_reobserves_after_fork_and_source_deletion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (before_fork, after_fork) in [
        (Some(false), Some(false)),
        (Some(true), Some(true)),
        (None, Some(false)),
        (None, Some(true)),
        (Some(false), None),
        (Some(true), None),
    ] {
        retained_tool_output_fork(
            last_unique_id,
            deps,
            provider,
            caller,
            true,
            ConsumeRoutes {
                before_fork,
                after_fork,
            },
        )
        .await?;
    }
    Ok(())
}

/// How the retained output is consumed before and after the fork: `None` reads it in the guest,
/// `Some(cancel)` pipes it through the host, cancelling one guest read first when `cancel`.
#[derive(Clone, Copy)]
struct ConsumeRoutes {
    before_fork: Option<bool>,
    after_fork: Option<bool>,
}

async fn retained_tool_output_fork(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    reobserve: bool,
    routes: ConsumeRoutes,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides::configured(|config| {
        config.retry.max_attempts = 0;
        config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        config.oplog.max_payload_size = 1;
    })
    .with_environment_state(&environment_state);
    let executor = start_with_local_resume_and(deps, &context, overrides.clone()).await?;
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
    let parent_name = agent_key!(CALLER_AGENT_TYPE, "retained-output-fork-parent");
    let parent = executor
        .start_agent(&caller_component.id, parent_name.clone())
        .await?;
    let consumed: Vec<u8> = executor
        .invoke_and_await_agent(
            &caller_component,
            &parent_name,
            "retain_tool_output",
            data_value!(false, false, false),
        )
        .await?
        .into_typed()?;
    assert!(consumed.is_empty());
    let history = executor.get_oplog(&parent, OplogIndex::INITIAL).await?;
    let source_attachment = history
        .iter()
        .find_map(|entry| {
            let PublicOplogEntry::ToolAttachmentRead(read) = &entry.entry else {
                return None;
            };
            let read = ToolAttachmentReadObservation::from_value(read.observation.value()).unwrap();
            is_primary_guest_read(&read.observation).then_some(read.attachment)
        })
        .expect("source output observation");
    let consumption = |pipe: Option<bool>| {
        let method = if pipe.is_some() {
            "pipe_retained_tool_output"
        } else {
            "consume_retained_tool_output"
        };
        (
            method,
            pipe.map_or_else(|| data_value!(), |cancel| data_value!(cancel)),
        )
    };
    let mut cut = history
        .last()
        .expect("completed producer history")
        .oplog_index;
    if reobserve {
        let (consume_method, consume_params) = consumption(routes.before_fork);
        let bytes: Vec<u8> = executor
            .invoke_and_await_agent(
                &caller_component,
                &parent_name,
                consume_method,
                consume_params,
            )
            .await?
            .into_typed()?;
        assert_eq!(
            bytes,
            [vec![0, 255, 19], b"retained-tail".to_vec()].concat()
        );
        executor
            .revert(
                &parent,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: cut,
                }),
            )
            .await?;
        cut = executor
            .get_oplog(&parent, OplogIndex::INITIAL)
            .await?
            .last()
            .expect("reverted history")
            .oplog_index;
    }
    let stored = executor.stored_oplog(&parent.agent_id).await;
    let original_payloads = stored
        .iter()
        .filter_map(|entry| match entry {
            OplogEntry::ToolAttachmentRead {
                observation,
                payload: Some(payload),
                ..
            } if observation.attachment == source_attachment => Some(payload),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(original_payloads.len(), if reobserve { 3 } else { 1 });
    assert!(
        original_payloads
            .iter()
            .all(|payload| matches!(payload, OplogPayload::External { .. })),
        "fork recovery must exercise external payload ownership"
    );
    let child = executor.fork_worker(&parent, cut).await?;
    executor.delete_worker(&parent).await?;
    drop(executor);

    // Each start needs its own emulated worker service, so the executor restarts by starting
    // anew rather than with `restart`.
    let executor = start_with_local_resume_and(deps, &context, overrides.clone()).await?;
    assert_eq!(executor.instance_load_count(&child.agent_id), 0);
    let (consume_method, consume_params) = consumption(routes.after_fork);
    let bytes: Vec<u8> = invoke_and_await_agent_by_id(
        &executor,
        &caller_component,
        &child,
        None,
        consume_method,
        consume_params,
    )
    .await?
    .into_typed()?;
    assert_eq!(
        bytes,
        [vec![0, 255, 19], b"retained-tail".to_vec()].concat()
    );
    assert!(executor.instance_load_count(&child.agent_id) > 0);
    drop(executor);

    let executor = start_with_local_resume_and(deps, &context, overrides).await?;
    let _: String = invoke_and_await_agent_by_id(
        &executor,
        &caller_component,
        &child,
        None,
        "replay_probe",
        data_value!(),
    )
    .await?
    .into_typed()?;
    let history = executor.get_oplog(&child, OplogIndex::INITIAL).await?;
    let reads = tool_attachment_reads(&history)
        .into_iter()
        .filter(|read| read.observation.attachment == source_attachment)
        .collect::<Vec<_>>();
    assert_eq!(
        reads.len(),
        if reobserve { 7 } else { 4 },
        "three original chunks and EOF, plus reference-only replacement observations"
    );
    assert_eq!(
        reads
            .iter()
            .take(4)
            .map(|read| read.payload.clone())
            .collect::<Vec<_>>(),
        vec![
            Some(b"marker:".to_vec()),
            Some(vec![0, 255, 19]),
            Some(b"retained-tail".to_vec()),
            None,
        ]
    );
    for (ordinal, read) in reads.iter().take(4).enumerate() {
        let read = &read.observation;
        assert_eq!(read.ordinal, ordinal as u64);
        assert_eq!(read.attachment, reads[0].observation.attachment);
        assert!(read.reobserves.is_none());
        assert!(
            if ordinal != 0 && routes.before_fork.is_some() {
                matches!(read.observation, StreamConsumerObservation::Host)
            } else {
                matches!(
                    read.observation,
                    StreamConsumerObservation::Guest {
                        parent_start_index: None,
                        invocation: Some(_),
                    }
                )
            },
            "unexpected observation {:?}",
            read.observation
        );
        assert_eq!(
            read.read_attempt_ordinal,
            ordinal as u64 + u64::from(ordinal != 0 && routes.before_fork == Some(true))
        );
    }
    for (replacement, original) in reads.iter().skip(4).zip(reads.iter().skip(1)) {
        let read = &replacement.observation;
        assert_eq!(read.reobserves, Some(original.index));
        assert_eq!(read.attachment, original.observation.attachment);
        assert_eq!(
            read.logical_invocation,
            original.observation.logical_invocation
        );
        assert_eq!(read.ordinal, original.observation.ordinal);
        assert_eq!(read.outcome, original.observation.outcome);
        assert!(
            if routes.after_fork.is_some() {
                matches!(read.observation, StreamConsumerObservation::Host)
            } else {
                matches!(
                    read.observation,
                    StreamConsumerObservation::Guest {
                        parent_start_index: None,
                        invocation: Some(_),
                    }
                )
            },
            "unexpected re-observation {:?}",
            read.observation
        );
        assert_eq!(
            read.read_attempt_ordinal,
            read.ordinal + u64::from(routes.after_fork == Some(true))
        );
        assert!(
            replacement.payload.is_none(),
            "re-observation must not copy original bytes"
        );
    }
    executor.delete_worker(&child).await?;
    Ok(())
}

async fn retained_tool_output_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    snapshots: bool,
) -> anyhow::Result<()> {
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides::configured(move |config| {
            config.retry.max_attempts = 0;
            if snapshots {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            }
        }),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment());
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let fixture = retained_output_cases(fixture, &mut checkpoints, snapshots).await?;
    let fixture = retained_failed_output_cases(fixture).await?;
    if snapshots {
        retained_stdin_closed_blocks_snapshots(fixture).await?;
    }
    assert!(
        checkpoints.try_next().is_none(),
        "replay must not repeat checkpoint HTTP effects"
    );
    drop(checkpoints);
    Ok(())
}

/// Retains a tool output across invocations after consuming none or one of its chunks, with and
/// without cancelled reads and with and without a crash before the next read, then consumes the
/// rest and checks that reconstruction keeps the original writes and reads. With `snapshots`,
/// checks that the unread attachment blocks a snapshot until it is consumed.
async fn retained_output_cases(
    mut fixture: RustProviderFixture,
    checkpoints: &mut PromiseCheckpointServer,
    snapshots: bool,
) -> anyhow::Result<RustProviderFixture> {
    for (cancel_read, cancel_ready, cancel_positive) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        for crash_before_read in [false, true] {
            let agent = agent_key!(
                CALLER_AGENT_TYPE,
                format!(
                    "retained-output-{cancel_read}-{cancel_ready}-{cancel_positive}-{crash_before_read}"
                )
            );
            let executor = &fixture.executor;
            let worker = executor
                .start_agent_with(
                    &fixture.caller.id,
                    agent.clone(),
                    checkpoints.agent_env("CALLER"),
                    Vec::new(),
                )
                .await?;
            let invocation = executor.invoke_and_await_agent(
                &fixture.caller,
                &agent,
                "retain_tool_output",
                data_value!(cancel_read, cancel_ready, cancel_positive),
            );
            let synchronize = async {
                if cancel_positive {
                    let checkpoint = reach_awaiting_promise(
                        &mut *checkpoints,
                        executor,
                        &worker.agent_id,
                        "retained-output-before-positive-cancel",
                    )
                    .await?;
                    let what = "the second primary read";
                    let reads = within(
                        SETTLE_TIMEOUT,
                        what,
                        poll_until(SETTLE_TIMEOUT, OPLOG_POLL_INTERVAL, what, || async {
                            let entries = executor.committed_oplog(&worker).await?;
                            let reads = primary_reads(&entries);
                            if reads.len() == 2 {
                                Ok(Ok(reads))
                            } else {
                                Ok(Err(format!("{} primary reads", reads.len())))
                            }
                        }),
                    )
                    .await??;
                    assert_eq!(reads[1].payload, Some(vec![0, 255, 19]));
                    let loads = executor.instance_load_count(&worker.agent_id);
                    if crash_before_read {
                        executor.simulated_crash(&worker).await?;
                    }
                    executor
                        .complete_promise_at(&worker, checkpoint.oplog_index)
                        .await?;
                    if crash_before_read {
                        let what = "the agent to load again after the crash";
                        within(
                            SETTLE_TIMEOUT,
                            what,
                            poll_until(SETTLE_TIMEOUT, OPLOG_POLL_INTERVAL, what, || async {
                                if executor.instance_load_count(&worker.agent_id) == loads {
                                    Ok(Err(format!("{loads} loads")))
                                } else {
                                    Ok(Ok(()))
                                }
                            }),
                        )
                        .await??;
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            let (result, ()) = tokio::try_join!(invocation, synchronize)?;
            let consumed: Vec<u8> = result.into_typed()?;
            assert_eq!(
                consumed,
                if cancel_positive {
                    vec![0, 255, 19]
                } else {
                    vec![]
                }
            );
            let retained = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let reads = primary_reads(&retained);
            assert_eq!(
                reads.len(),
                if cancel_positive { 2 } else { 1 },
                "only consumed chunks own read records"
            );
            assert_eq!(reads[0].payload.as_deref(), Some(b"marker:".as_slice()));
            let creation_start = reads[0].observation.attachment.creation_start;
            if snapshots {
                executor
                    .invoke_and_await_agent(&fixture.caller, &agent, "replay_probe", data_value!())
                    .await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                assert!(
                    !entries
                        .snapshot_indexes()
                        .iter()
                        .any(|snapshot| *snapshot > creation_start),
                    "an unread attachment must prevent a snapshot from cutting its constructor"
                );
            }
            if crash_before_read {
                fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
                assert_eq!(fixture.executor.instance_load_count(&worker.agent_id), 0);
            }
            let executor = &fixture.executor;
            let bytes: Vec<u8> = executor
                .invoke_and_await_agent(
                    &fixture.caller,
                    &agent,
                    "consume_retained_tool_output",
                    data_value!(),
                )
                .await?
                .into_typed()?;
            assert_eq!(
                bytes,
                if cancel_positive {
                    b"retained-tail".to_vec()
                } else {
                    [vec![0, 255, 19], b"retained-tail".to_vec()].concat()
                }
            );
            if crash_before_read {
                assert!(executor.instance_load_count(&worker.agent_id) > 0);
            }
            if snapshots {
                executor
                    .wait_for_snapshot_after(&worker, creation_start, SETTLE_TIMEOUT)
                    .await?;
            }
            fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
            let executor = &fixture.executor;
            assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
            let _: String = executor
                .invoke_and_await_agent(&fixture.caller, &agent, "replay_probe", data_value!())
                .await?
                .into_typed()?;
            assert!(executor.instance_load_count(&worker.agent_id) > 0);
            let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert_eq!(
                oplog.starts_of(TOOL_OUTPUT_WRITE_FN).len(),
                3,
                "reconstruction must retain the original output writes"
            );
            let reads = primary_reads(&oplog);
            assert_eq!(reads.len(), 4, "three consumed chunks and one EOF");
            assert_eq!(
                reads
                    .iter()
                    .map(|read| read.payload.clone())
                    .collect::<Vec<_>>(),
                vec![
                    Some(b"marker:".to_vec()),
                    Some(vec![0, 255, 19]),
                    Some(b"retained-tail".to_vec()),
                    None,
                ]
            );
            for (ordinal, read) in reads.iter().enumerate() {
                assert_eq!(read.observation.ordinal, ordinal as u64);
                assert_eq!(
                    read.observation.logical_invocation,
                    reads[0].observation.logical_invocation
                );
                assert!(read.observation.reobserves.is_none());
            }
            executor.delete_worker(&worker).await?;
        }
    }
    Ok(fixture)
}

/// Retains a tool output whose source failed, with and without a crash before its EOF is read,
/// and checks that the consumer reads one error and then EOF.
async fn retained_failed_output_cases(
    mut fixture: RustProviderFixture,
) -> anyhow::Result<RustProviderFixture> {
    for crash_before_eof in [false, true] {
        let agent = agent_key!(
            CALLER_AGENT_TYPE,
            format!("retained-error-{crash_before_eof}")
        );
        let worker = fixture
            .executor
            .start_agent(&fixture.caller.id, agent.clone())
            .await?;
        fixture
            .executor
            .invoke_and_await_agent(
                &fixture.caller,
                &agent,
                "retain_failed_tool_output",
                data_value!(),
            )
            .await?;
        if crash_before_eof {
            fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
            assert_eq!(fixture.executor.instance_load_count(&worker.agent_id), 0);
        }
        let executor = &fixture.executor;
        let bytes: Vec<u8> = executor
            .invoke_and_await_agent(
                &fixture.caller,
                &agent,
                "consume_retained_tool_output",
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert!(
            bytes.is_empty(),
            "a consumed failure must be followed by EOF"
        );
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let reads = primary_reads(&oplog);
        assert_eq!(
            reads
                .iter()
                .filter(|read| matches!(
                    read.observation.outcome,
                    ToolAttachmentReadOutcome::Error { .. }
                ))
                .count(),
            1
        );
        assert!(matches!(
            reads.last().unwrap().observation.outcome,
            ToolAttachmentReadOutcome::Eof { .. }
        ));
        executor.delete_worker(&worker).await?;
    }
    Ok(fixture)
}

/// Retains a stdin-closed watcher, and checks that it blocks snapshots after its stdin
/// constructor across restarts, also after it resolves, until the caller drops it.
async fn retained_stdin_closed_blocks_snapshots(
    mut fixture: RustProviderFixture,
) -> anyhow::Result<()> {
    let agent = agent_key!(CALLER_AGENT_TYPE, "retained-stdin-closed");
    let worker = fixture
        .executor
        .start_agent(&fixture.caller.id, agent.clone())
        .await?;
    fixture
        .executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent,
            "retain_stdin_closed",
            data_value!(),
        )
        .await?;
    let entries = fixture
        .executor
        .get_oplog(&worker, OplogIndex::INITIAL)
        .await?;
    let constructor = entries
        .first_index_of(|entry| is_start_of(entry, "golem::tool::host::create-stdin"))
        .expect("stdin constructor");
    for method in ["replay_probe", "wait_retained_stdin_closed"] {
        let executor = &fixture.executor;
        let result: String = executor
            .invoke_and_await_agent(&fixture.caller, &agent, method, data_value!())
            .await?
            .into_typed()?;
        if method == "wait_retained_stdin_closed" {
            assert_eq!(
                result,
                "ByteStreamCloseCause::Failed(ByteStreamFailure::Abandoned)"
            );
            executor
                .invoke_and_await_agent(&fixture.caller, &agent, "replay_probe", data_value!())
                .await?;
        }
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert!(
            !entries
                .snapshot_indexes()
                .iter()
                .any(|snapshot| *snapshot > constructor),
            "a retained closure watcher must prevent snapshots even after it resolves"
        );
        fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    }
    let executor = &fixture.executor;
    executor
        .invoke_and_await_agent(
            &fixture.caller,
            &agent,
            "drop_retained_stdin_closed",
            data_value!(),
        )
        .await?;
    executor
        .wait_for_snapshot_after(&worker, constructor, SETTLE_TIMEOUT)
        .await?;
    executor.delete_worker(&worker).await?;
    Ok(())
}

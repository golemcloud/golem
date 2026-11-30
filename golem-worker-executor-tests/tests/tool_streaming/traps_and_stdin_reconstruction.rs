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
    StreamEvidence, assert_evidence, rust_provider_deployment, start_with_agent_sockets,
    wait_for_active_tool_operations, wait_for_promise_checkpoint_to_await,
};
use super::*;
use test_r::{test, timeout};

type HttpGateState = (
    Arc<tokio::sync::Barrier>,
    tokio::sync::mpsc::UnboundedSender<(String, Vec<u8>)>,
    tokio::sync::mpsc::UnboundedSender<(String, Vec<u8>)>,
);

async fn gated_http_stream(State(state): State<HttpGateState>, request: Request) -> Response<Body> {
    let tag = request.uri().path().trim_start_matches('/').to_string();
    let mut request_body = request.into_body().into_data_stream();
    let first = request_body
        .next()
        .await
        .expect("gated HTTP request has an initial body chunk")
        .expect("read gated HTTP request body");
    state
        .1
        .send((tag.clone(), first.to_vec()))
        .expect("record initial gated HTTP upload");
    state.0.wait().await;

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
            .2
            .send((tag, received))
            .expect("record completed gated HTTP upload");
    });

    Response::builder()
        .status(200)
        .body(Body::from_stream(ReceiverStream::new(response_rx)))
        .expect("build gated HTTP response")
}

async fn start_gated_http_server() -> (
    u16,
    tokio::task::JoinHandle<()>,
    tokio::sync::mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    tokio::sync::mpsc::UnboundedReceiver<(String, Vec<u8>)>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gated HTTP server");
    let port = listener.local_addr().expect("gated HTTP address").port();
    let (first_tx, first_rx) = tokio::sync::mpsc::unbounded_channel();
    let (complete_tx, complete_rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route("/{tag}", post(gated_http_stream))
        .with_state((
            Arc::new(tokio::sync::Barrier::new(2)),
            first_tx,
            complete_tx,
        ));
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve gated HTTP requests");
    });
    (port, task, first_rx, complete_rx)
}

async fn start_trap_attempt_server() -> (u16, tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind trap-attempt server");
    let port = listener.local_addr().expect("trap-attempt address").port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let recorded_attempts = attempts.clone();
    let task = tokio::spawn(async move {
        loop {
            let (mut connection, _) = listener
                .accept()
                .await
                .expect("accept trap-attempt connection");
            connection
                .write_all(&[u8::from(
                    recorded_attempts.fetch_add(1, Ordering::SeqCst) != 0,
                )])
                .await
                .expect("write trap-attempt response");
        }
    });
    (port, task, attempts)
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
    let (http_port, http_server, mut first_http_uploads, mut complete_http_uploads) =
        start_gated_http_server().await;
    let (trap_once_port, trap_once_server, _trap_attempts) = start_trap_attempt_server().await;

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

    let agent_id = agent_key!("ToolStreamingCaller", "rust-live");
    let mut env = HashMap::new();
    env.insert("HTTP_GATE_PORT".to_string(), http_port.to_string());
    env.insert("TRAP_ONCE_PORT".to_string(), trap_once_port.to_string());
    let worker_id = executor
        .start_agent_with(&caller_component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let owned_agent_id = worker_id.clone();
    let account = callers::account(AccountId::new());
    let principal_context: Vec<String> = executor
        .invoke_and_await_agent_as_caller(
            &caller_component,
            &agent_id,
            account.clone(),
            "principal_context",
            data_value!(),
        )
        .await?
        .into_typed()?;
    // The agent sees the account in both roles. The tool that it calls keeps the account as the
    // original caller and sees the agent, and the tool that this tool calls sees the tool.
    let agent = callers::agent_in(
        worker_id.agent_id,
        agent_id.agent_type.clone(),
        executor.get_worker_metadata(&worker_id).await?.fingerprint,
        context.default_environment_id,
    )
    .immediate;
    let tool = callers::tool_principal(context.default_environment_id, "streaming");
    assert_eq!(
        principal_context,
        [
            callers::caller_text(&account),
            callers::caller_text(&Caller {
                immediate: agent,
                ..account.clone()
            }),
            callers::caller_text(&Caller {
                immediate: tool,
                ..account
            }),
        ]
    );

    let marker_result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "marker_before_eof",
            data_value!(b"first".to_vec(), b"second".to_vec()),
        ),
    )
    .await;
    let marker: StreamEvidence = match marker_result {
        Ok(result) => result?.into_typed()?,
        Err(_) => {
            let active = executor.active_entity_metadata(&owned_agent_id).await;
            anyhow::bail!("marker-before-EOF call timed out; active metadata: {active:#?}")
        }
    };
    assert_evidence(&marker, b"marker:firstsecond", 2, 11);

    let alternating_chunks = (0..128_u16)
        .map(|index| vec![(index % 251) as u8; 4096])
        .collect::<Vec<_>>();
    let alternating_output = alternating_chunks.concat();
    let alternating: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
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
            &caller_component,
            &agent_id,
            "collect",
            data_value!("echo", binary_input.clone(), 2_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&echo, &binary_input, 4, binary_input.len() as u64);

    let empty: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect",
            data_value!("empty", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&empty, b"", 0, 0);

    let binary: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect",
            data_value!("binary", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&binary, &[0, 255, 1, 128, 0, 13, 10, 254], 0, 0);

    let fragmented: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect",
            data_value!("fragmented", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    assert_evidence(&fragmented, &[b'f', b'r', b'a', b'g', 0, 255], 0, 0);

    let partial_error: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "result_before_stdout",
            data_value!("declared-error"),
        )
        .await?
        .into_typed()?;
    assert_eq!(partial_error.output, b"marker:");
    assert!(partial_error.completion.contains("Declared"));

    let concurrent: Vec<Vec<u8>> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "two_live_calls",
            data_value!(b"left".to_vec(), b"right".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        concurrent,
        [b"marker:left".to_vec(), b"marker:right".to_vec()]
    );

    let left_first = b"left-first\0".to_vec();
    let left_rest = vec![255, b'l', b'e', b'f', b't'];
    let right_first = b"right-first\0".to_vec();
    let right_rest = vec![128, b'r', b'i', b'g', b'h', b't'];
    let http: Vec<StreamEvidence> = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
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
        let (tag, bytes) =
            tokio::time::timeout(std::time::Duration::from_secs(5), first_http_uploads.recv())
                .await
                .expect("initial gated HTTP upload checkpoint timed out")
                .expect("initial gated HTTP upload channel closed");
        initial_uploads.insert(tag, bytes);

        let (tag, bytes) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            complete_http_uploads.recv(),
        )
        .await
        .expect("completed gated HTTP upload checkpoint timed out")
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

    let capable_input = b"staged-capable-input".to_vec();
    let capable: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect_capable",
            data_value!("/capable.bin", capable_input.clone()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&capable, &capable_input, 1, capable_input.len() as u64);
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/capable.bin")
            .await?,
        capable_input
    );

    let stdout_only_capable_input = b"stdout-only-capable".to_vec();
    let started_contracts: Vec<Vec<u8>> = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "started_invocation_contracts",
            data_value!(
                "/stdout-only-capable.bin",
                stdout_only_capable_input.clone()
            ),
        ),
    )
    .await
    .expect("started invocation contract checks timed out")?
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
            .get_file_contents(&worker_id, "/stdout-only-capable.bin")
            .await?,
        stdout_only_capable_input
    );

    let raw_agent_id = agent_key!("ToolStreamingCaller", "rust-raw-modes");
    let raw_worker_id = executor
        .start_agent(&caller_component.id, raw_agent_id.clone())
        .await?;
    let raw_modes: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
            &raw_agent_id,
            "raw_modes_and_handles",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        raw_modes,
        ["invoke-and-await", "invoke", "async-invoke-and-await",]
    );

    let raw_handles: Vec<String> = executor
        .invoke_and_await_agent(
            &caller_component,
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
            &caller_component,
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
    let raw_entity_starts = raw_oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::entity::invoke"
            )
        })
        .count();
    assert!(raw_entity_starts >= 9, "{raw_oplog:#?}");
    for start in raw_oplog.iter().filter_map(|entry| match &entry.entry {
        PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
            Some(entry.oplog_index)
        }
        _ => None,
    }) {
        assert!(
            raw_oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(params) if params.start_index == start)
                    || matches!(&entry.entry, PublicOplogEntry::Cancelled(params) if params.start_index == start)
            }),
            "raw lifecycle entity Start {start} was not settled"
        );
    }
    executor.simulated_crash(&raw_worker_id).await?;
    let _: String = executor
        .invoke_and_await_agent(
            &caller_component,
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
        replayed_raw_oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::Start(params)
                        if params.function_name == "golem::entity::invoke"
                )
            })
            .count(),
        raw_entity_starts,
        "replay after cancellation and observer/output detach repeated a tool effect"
    );
    if let Some(active) = executor
        .active_entity_metadata(&raw_worker_id.clone())
        .await
    {
        assert!(active.tool_operations.operations.is_empty());
        assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
    }
    executor.delete_worker(&raw_worker_id).await?;

    eprintln!("starting stdout_drop_preserves_sibling");
    let stdout_drop_result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "stdout_drop_preserves_sibling",
            data_value!(),
        ),
    )
    .await;
    let stdout_drop: Vec<String> = match stdout_drop_result {
        Ok(result) => result?.into_typed()?,
        Err(_) => {
            let active = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.active_entity_metadata(&owned_agent_id),
            )
            .await;
            let oplog = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.get_oplog(&worker_id, OplogIndex::INITIAL),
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
            &caller_component,
            &agent_id,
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

    let nested: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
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
    let nested_capable_result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "collect",
            data_value!(
                "nested-capable-parent-end",
                nested_capable_input.clone(),
                2_u32
            ),
        ),
    )
    .await;
    let nested_capable: StreamEvidence = match nested_capable_result {
        Ok(result) => result?.into_typed()?,
        Err(_) => {
            let active = executor.active_entity_metadata(&owned_agent_id).await;
            anyhow::bail!("nested capable parent-end call timed out; active metadata: {active:#?}")
        }
    };
    assert_evidence(&nested_capable, b"nested-capable-started", 0, 0);
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/nested-capable-parent-end.bin")
            .await?,
        nested_capable_input
    );
    let nested_oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let entity_starts = nested_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
                Some((entry.oplog_index, params.parent_start_index))
            }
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
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "capable_modes_and_cohorts",
            data_value!(),
        )
        .await?
        .into_typed()?;
    assert_eq!(
        capable_modes,
        [
            "synchronous",
            "reverse-synchronous",
            "reverse-result-cohort",
            "parent-end-async",
            "parent-end-no-body",
            "parent-end-fire-and-forget",
        ]
    );
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/capable-order.log")
            .await?,
        b"R1R2S1S2P1P2".as_slice()
    );
    for (path, expected) in [
        ("/capable-sync.bin", b"sync".as_slice()),
        ("/capable-r1.bin", b"reverse-first".as_slice()),
        ("/capable-r2.bin", b"reverse-second".as_slice()),
        ("/capable-s1.bin", b"first".as_slice()),
        ("/capable-s2.bin", b"second".as_slice()),
        ("/capable-parent-async.bin", b"parent-async".as_slice()),
        ("/capable-parent-fire.bin", b"parent-fire".as_slice()),
    ] {
        assert_eq!(
            executor.get_file_contents(&worker_id, path).await?,
            expected
        );
    }
    assert!(
        executor
            .get_file_contents(&worker_id, "/capable-parent-no-body.bin")
            .await
            .is_err(),
        "cancelled no-body parent cohort member must never execute"
    );

    let nested_lane_input = b"nested-lane-inheritance".to_vec();
    let nested_lane: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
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
            executor.get_file_contents(&worker_id, path).await?,
            nested_lane_input
        );
    }
    assert_eq!(
        executor
            .get_file_contents(&worker_id, "/capable-order.log")
            .await?,
        b"R1R2S1S2P1P2NO".as_slice()
    );

    let trap_once_oplog_start = executor.oplog_max_index(&worker_id).await?;
    let trap_once_input = b"durable-capable-effect".to_vec();
    let trap_once: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent_id,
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
            .get_file_contents(&worker_id, "/capable-trap-once.bin")
            .await?,
        trap_once_input
    );
    let trap_once_oplog = executor
        .get_oplog(&worker_id, trap_once_oplog_start)
        .await?;
    let trap_once_entity_starts = trap_once_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "golem::entity::invoke" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        trap_once_entity_starts.len(),
        1,
        "trap recovery must retain the original entity Start"
    );
    let durable_effects = trap_once_oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::api::generate_idempotency-key"
                        && params.parent_start_index == Some(trap_once_entity_starts[0])
            )
        })
        .count();
    assert_eq!(
        durable_effects, 1,
        "trap recovery must consume the recorded nested durable effect exactly once"
    );

    if let Some(active) = executor.active_entity_metadata(&owned_agent_id).await {
        assert!(active.tool_operations.operations.is_empty());
        assert!(active.lane.holder.is_none());
        assert_eq!(active.lane.active_invocation_count, 0);
        assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
    }
    http_server.abort();
    trap_once_server.abort();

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

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.limits.max_tool_attachment_bytes = CAPACITY;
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

    for (name, method, calls) in [
        ("interrupt-stdin", "hold_open_stdin", 3_u32),
        ("interrupt-stdout", "hold_unread_stdout", 1_u32),
    ] {
        let held_agent_id = agent_key!("ToolStreamingCaller", name);
        let held_worker_id = executor
            .start_agent(&caller_component.id, held_agent_id.clone())
            .await?;
        let held_owned_agent_id = held_worker_id.clone();
        executor
            .invoke_agent(
                &caller_component,
                &held_agent_id,
                method,
                data_value!(calls),
            )
            .await?;
        wait_for_active_tool_operations(&executor, &held_owned_agent_id, calls as usize).await?;
        if method == "hold_unread_stdout" {
            let stdout = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    if let Some(stdout) = executor
                        .active_entity_metadata(&held_owned_agent_id)
                        .await
                        .and_then(|active| active.tool_operations.operations.into_iter().next())
                        .and_then(|operation| operation.stdout)
                        && stdout.buffered_bytes == CAPACITY
                    {
                        break stdout;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .map_err(|_| {
                anyhow::anyhow!("await-result-before-read never reached bounded backpressure")
            })?;
            assert_eq!(stdout.capacity_bytes, CAPACITY);
            assert_eq!(stdout.accepted_bytes, CAPACITY as u64);
            assert_eq!(stdout.delivered_bytes, 0);
            assert!(!stdout.terminal_selected);
        }
        executor.interrupt(&held_worker_id).await?;
        if let Some(active) = executor.active_entity_metadata(&held_owned_agent_id).await {
            assert!(active.tool_operations.operations.is_empty());
            assert!(active.lane.holder.is_none());
            assert_eq!(active.lane.active_invocation_count, 0);
            assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
        }
        executor.delete_worker(&held_worker_id).await?;
    }

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn rust_tool_trap_isolated_with_partial_effects_and_completed_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (allocation, pressure) in [(false, false), (true, false), (true, true)] {
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::default());
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                environment_state_service: Some(environment_state.clone()),
                configure: Some(Arc::new(move |config| {
                    config.memory.system_memory_override = Some(64 * 1024 * 1024);
                    config.memory.worker_memory_ratio = 1.0;
                    config.memory.component_size_coefficient = 0.0;
                    config.retry = RetryConfig {
                        max_attempts: 2,
                        min_delay: std::time::Duration::from_millis(1),
                        max_delay: std::time::Duration::from_millis(1),
                        multiplier: 1.0,
                        max_jitter_factor: None,
                    };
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

        let (effect_port, mut effects, effect_server) =
            middleware_acceptance::start_probe_effect_server().await;
        let agent_id = agent_key!("ToolStreamingCaller", "rust-trap");
        let mut env = HashMap::from([(
            "MIDDLEWARE_PROBE_EFFECT_PORT".to_string(),
            effect_port.to_string(),
        )]);
        if allocation {
            env.insert("TOOL_TRAP_ALLOCATION".to_string(), "1".to_string());
        }
        let worker_id = executor
            .start_agent_with(&caller_component.id, agent_id.clone(), env, Vec::new())
            .await?;
        let owner = worker_id.clone();
        let victim = if pressure {
            let component = executor
                .component_dep(&context.default_environment_id, large_dynamic_memory)
                .store()
                .await?;
            let agent = agent_key!("LargeDynamicMemoryAgent", "tool-reacquire-victim");
            let worker = executor.start_agent(&component.id, agent.clone()).await?;
            let work = tokio::spawn({
                let executor = executor.clone();
                async move {
                    executor
                        .invoke_and_await_agent(
                            &component,
                            &agent,
                            "run_with_memory_and_work",
                            data_value!(30u64, 60_000u64),
                        )
                        .await
                }
            });
            let owned = worker.clone();
            tokio::time::timeout(Duration::from_secs(10), async {
                while executor
                    .worker_memory_requirement(&owned)
                    .await
                    .unwrap_or(0)
                    < 30 * 1024 * 1024
                {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            assert!(executor.worker_eviction_class(&owned).await.is_none());
            let owner_bytes = executor.worker_memory_requirement(&owner).await?;
            let victim_bytes = executor.worker_memory_requirement(&owned).await?;
            assert!(owner_bytes + victim_bytes <= 64 * 1024 * 1024);
            assert!(owner_bytes + 40 * 1024 * 1024 <= 64 * 1024 * 1024);
            assert!(owner_bytes + victim_bytes + 40 * 1024 * 1024 > 64 * 1024 * 1024);
            Some((worker, work))
        } else {
            None
        };
        let invocation = executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "permanent_tool_trap_isolation",
            data_value!(),
        );
        tokio::pin!(invocation);
        if let Some((victim, work)) = victim {
            tokio::select! {
                result = &mut invocation => panic!("tool finished before capacity OOM: {result:?}"),
                failure = tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                        if oplog.iter().any(|entry| matches!(&entry.entry,
                            PublicOplogEntry::Error(error) if error.error == "Out of memory")) {
                            return Ok::<(), anyhow::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }) => { failure??; }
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
        assert_eq!(effects.recv().await.as_deref(), Some("permanent-tool-trap"));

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
        let recovery_errors = before
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Error(error)
                    if error.error == "Out of memory")
            })
            .count();
        assert_eq!(recovery_errors, usize::from(pressure), "{before:#?}");
        assert_eq!(
            before
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
            recovery_errors
        );

        executor.simulated_crash(&worker_id).await?;
        let fresh: StreamEvidence = executor
            .invoke_and_await_agent(
                &caller_component,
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
            effects.try_recv().is_err(),
            "completed HTTP effect repeated during replay"
        );
        let repeated: Vec<String> = executor
            .invoke_and_await_agent(
                &caller_component,
                &agent_id,
                "permanent_tool_trap_isolation",
                data_value!(),
            )
            .await?
            .into_typed()?;
        assert_eq!(repeated, result);
        assert_eq!(effects.recv().await.as_deref(), Some("permanent-tool-trap"));
        assert!(
            effects.try_recv().is_err(),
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
            after
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
            recovery_errors
        );
        let owner = worker_id.clone();
        if let Some(active) = executor.active_entity_metadata(&owner).await {
            assert!(active.tool_operations.operations.is_empty());
            assert!(active.lane.holder.is_none());
        }
        effect_server.abort();
    }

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
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.retry = RetryConfig {
                    max_attempts: 1,
                    min_delay: std::time::Duration::from_millis(1),
                    max_delay: std::time::Duration::from_millis(1),
                    multiplier: 1.0,
                    max_jitter_factor: None,
                };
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

    // Observe Store context destruction without re-entering a poisoned guest event loop.
    let healthy_agent = agent_key!("ToolStreamingCaller", "settlement-eof-control");
    let healthy_worker = executor
        .start_agent(&caller_component.id, healthy_agent.clone())
        .await?;
    let mut healthy_probe = executor.probe_entity_store_disposal(&healthy_worker.agent_id);
    let healthy: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &healthy_agent,
            "marker_before_eof",
            data_value!(b"first".to_vec(), b"second".to_vec()),
        )
        .await?
        .into_typed()?;
    assert_evidence(&healthy, b"marker:firstsecond", 2, 11);
    let healthy_start =
        tokio::time::timeout(std::time::Duration::from_secs(30), healthy_probe.recv())
            .await?
            .expect("healthy Store context destruction receipt");
    let healthy_oplog = executor
        .get_oplog(&healthy_worker, OplogIndex::INITIAL)
        .await?;
    assert!(healthy_oplog.iter().any(|entry| {
        entry.oplog_index == healthy_start
            && matches!(&entry.entry, PublicOplogEntry::Start(params)
                if params.function_name == "golem::entity::invoke")
    }));
    assert!(healthy_oplog.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::End(params)
            if params.start_index == healthy_start)
    }));
    eprintln!("EOF control Start {healthy_start}: Store context destroyed");

    let agent_id = agent_key!("ToolStreamingCaller", "trap-with-blocked-sibling");
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let mut disposal_probe = executor.probe_entity_store_disposal(&worker_id.agent_id);
    let owned_agent_id = worker_id.clone();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "trap_with_blocked_sibling",
            data_value!(),
        ),
    )
    .await;
    let result = match result {
        Ok(result) => result,
        Err(_) => {
            let active = executor.active_entity_metadata(&owned_agent_id).await;
            anyhow::bail!(
                "guest trap did not drain its blocked sibling; active metadata: {active:#?}"
            );
        }
    };
    result?;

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

    let cleanup = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if executor
                .active_entity_metadata(&owned_agent_id)
                .await
                .is_none_or(|active| {
                    active.tool_operations.operations.is_empty()
                        && active.lane.holder.is_none()
                        && active.lane.active_invocation_count == 0
                        && active.slots.iter().all(|slot| slot.invocations.is_empty())
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    if cleanup.is_err() {
        let active = executor.active_entity_metadata(&owned_agent_id).await;
        anyhow::bail!(
            "timed out waiting for guest-trap owner cleanup; active metadata: {active:#?}"
        );
    }
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .iter()
        .rev()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
                .then_some(entry.oplog_index)
        })
        .expect("failed invocation has an AgentInvocationStarted entry");
    let entity_starts = oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.parent_start_index == Some(invocation_start)
                        && params.function_name == "golem::entity::invoke"
            )
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(
        entity_starts.len(),
        2,
        "the trapped operation and its already-running blocked sibling must both be durable"
    );
    assert!(
        oplog.iter().all(|entry| {
            !matches!(&entry.entry, PublicOplogEntry::Cancelled(params)
                if entity_starts.contains(&params.start_index))
        }),
        "an unrelated sibling must not be cancelled"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(end) if entity_starts.contains(&end.start_index)))
            .count(),
        2
    );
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
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.retry = RetryConfig {
                    max_attempts: 1,
                    min_delay: std::time::Duration::from_millis(1),
                    max_delay: std::time::Duration::from_millis(1),
                    multiplier: 1.0,
                    max_jitter_factor: None,
                };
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

    let agent_id = agent_key!("ToolStreamingCaller", format!("trap-{lifecycle}"));
    let worker_id = executor
        .start_agent(&caller_component.id, agent_id.clone())
        .await?;
    let owner = worker_id.clone();
    let mut disposals = executor.probe_entity_store_disposal(&worker_id.agent_id);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &caller_component,
            &agent_id,
            "trap_with_sibling_lifecycle",
            data_value!(lifecycle),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("{lifecycle} waiter did not wake after isolated tool trap"))?;
    result?;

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
    if let Some(active) = executor.active_entity_metadata(&owner).await {
        assert!(active.tool_operations.operations.is_empty());
        assert!(active.lane.holder.is_none());
        assert_eq!(active.lane.active_invocation_count, 0);
        assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
    }

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("failed invocation has an AgentInvocationStarted entry")
        .oplog_index;
    let entity_starts = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.parent_start_index == Some(invocation_start)
                    && start.function_name == "golem::entity::invoke" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        entity_starts.len(),
        2,
        "the sibling and trap are both admitted"
    );
    let mut sorted_starts = entity_starts.clone();
    sorted_starts.sort();
    assert_eq!(destroyed, sorted_starts);
    assert!(
        oplog.iter().all(|entry| {
            !matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled) if entity_starts.contains(&cancelled.start_index))
        }),
        "the unrelated {lifecycle} sibling must not be cancelled"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(end) if entity_starts.contains(&end.start_index)))
            .count(),
        2
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| entry.oplog_index > invocation_start
                && matches!(entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        0
    );

    let settled = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        settled
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.parent_start_index == Some(invocation_start)
                        && start.function_name == "golem::entity::invoke")
            })
            .count(),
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
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.retry = RetryConfig {
                    max_attempts: 1,
                    min_delay: std::time::Duration::from_millis(1),
                    max_delay: std::time::Duration::from_millis(1),
                    multiplier: 1.0,
                    max_jitter_factor: None,
                };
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

    for (name, method) in [
        ("trap-with-waiter", "collect"),
        ("trap-after-result-drop", "drop_trapping_result"),
        ("trap-fire-and-forget", "fire_and_forget_trap"),
    ] {
        let agent_id = agent_key!("ToolStreamingCaller", name);
        let worker_id = executor
            .start_agent(&caller_component.id, agent_id.clone())
            .await?;
        let result = if method == "collect" {
            executor
                .invoke_and_await_agent(
                    &caller_component,
                    &agent_id,
                    method,
                    data_value!("trap", Vec::<u8>::new(), 1_u32),
                )
                .await
        } else {
            executor
                .invoke_and_await_agent(&caller_component, &agent_id, method, data_value!())
                .await
        };
        result?;

        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let invocation_start = oplog
            .iter()
            .rev()
            .find_map(|entry| {
                matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
                    .then_some(entry.oplog_index)
            })
            .expect("failed invocation has an AgentInvocationStarted entry");
        assert!(
            oplog.iter().any(|entry| {
                entry.oplog_index > invocation_start
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            }),
            "{method} must finish despite a detached tool trap"
        );
        let entity_starts = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params)
                    if params.parent_start_index == Some(invocation_start)
                        && params.function_name == "golem::entity::invoke" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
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
    }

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
    for cancel_read in [false, true] {
        unread_stdin_reconstructs_before_downstream_reads(
            last_unique_id,
            deps,
            provider,
            caller,
            StdinRecoveryCase::Piped { cancel_read },
        )
        .await?;
    }
    Ok(())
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
    unread_stdin_reconstructs_before_downstream_reads(
        last_unique_id,
        deps,
        provider,
        caller,
        StdinRecoveryCase::Direct,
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
    unread_stdin_reconstructs_before_downstream_reads(
        last_unique_id,
        deps,
        provider,
        caller,
        StdinRecoveryCase::FailedReceipt,
    )
    .await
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
    unread_stdin_reconstructs_before_downstream_reads(
        last_unique_id,
        deps,
        provider,
        caller,
        StdinRecoveryCase::FailedReceiptWithoutTool,
    )
    .await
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

enum StdinAdmissionCase {
    Waits,
    Writes,
    IdenticalWrites,
    IdenticalWaits,
}

async fn direct_stdin_reversed_replay_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    caller: &PrecompiledComponent,
    case: StdinAdmissionCase,
) -> anyhow::Result<()> {
    let identical = matches!(case, StdinAdmissionCase::IdenticalWrites);
    let same_watcher = matches!(case, StdinAdmissionCase::IdenticalWaits);
    let writes = matches!(
        case,
        StdinAdmissionCase::Writes | StdinAdmissionCase::IdenticalWrites
    );
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.retry.max_attempts = 0;
                config.limits.max_tool_attachment_bytes = 64;
            })),
            ..Default::default()
        },
    )
    .await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, caller)
        .store()
        .await?;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!("ToolStreamingCaller", "stdin-wait-order");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let mut live_write = writes.then(|| {
        executor.gate_next_replay_access_admission(
            &worker.agent_id,
            "tool-stdin-writer::write",
            ReplayAdmissionStage::AfterToolOutputAccepted,
        )
    });
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        if same_watcher {
            "identical_stdin_wait_order"
        } else if identical {
            "identical_stdin_write_order"
        } else if writes {
            "direct_stdin_write_order"
        } else {
            "direct_stdin_wait_order"
        },
        data_value!(),
    );
    let synchronize = async {
        if let Some(gate) = &mut live_write {
            tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
            let first = checkpoints.reach("first-stdin-write-accepted").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &first).await?;
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, first.oplog_index).await?,
                    Vec::new(),
                )
                .await?;
            if !identical {
                let second = checkpoints.reach("second-stdin-write-done").await?;
                wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &second).await?;
                executor
                    .complete_promise(
                        &executor.context.default_environment_id,
                        &executor.promise_id(&worker, second.oplog_index).await?,
                        Vec::new(),
                    )
                    .await?;
                gate.release();
            }
        }
        if same_watcher {
            let started = checkpoints.reach("same-watcher-started").await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &started).await?;
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, started.oplog_index).await?,
                    Vec::new(),
                )
                .await?;
        }
        let checkpoint = checkpoints.reach("direct-stdin-waits-done").await?;
        wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint).await?;
        if identical {
            live_write
                .take()
                .expect("first write delivery gate")
                .release();
        }
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let mut waits: Vec<_> = entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::tool::host::tool-stdin-closed::wait" =>
                {
                    Some((
                        start.invocation_id.expect("wait invocation identity"),
                        entry.oplog_index,
                    ))
                }
                _ => None,
            })
            .collect();
        // Import initiation order is stable; concurrent Start append order is not.
        waits.sort_by_key(|(invocation_id, _)| *invocation_id);
        let waits: Vec<_> = waits.into_iter().map(|(_, index)| index).collect();
        assert_eq!(waits.len(), if identical { 0 } else { 2 });
        if same_watcher {
            assert!(
                entries.iter().any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::Cancelled(cancel) if cancel.start_index == waits[0]
                )),
                "first wait must be cancelled before closing stdin"
            );
            assert!(entries.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::CompletionDelivered(delivery) if delivery.start_index == waits[1]
            )), "second wait must receive the close cause");
        } else if !identical {
            let first_cause = entries
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) if end.start_index == waits[0] => Some(
                        golem_common::model::oplog::HostResponseToolAttachmentClosed::from_value(
                            end.response.as_ref().expect("wait response").value(),
                        )
                        .expect("decode wait response")
                        .cause,
                    ),
                    _ => None,
                })
                .expect("first wait End");
            assert_eq!(
                first_cause,
                golem_common::model::oplog::attachment::ByteStreamCloseCause::Finished
            );
        }
        let loads = executor.instance_load_count(&worker.agent_id);
        let mut first_wait = executor.gate_next_replay_access_admission(
            &worker.agent_id,
            if writes {
                "tool-stdin-writer::write"
            } else {
                "tool-stdin-closed::wait"
            },
            ReplayAdmissionStage::BeforeScope,
        );
        let mut first_finish = executor.gate_next_replay_access_admission(
            &worker.agent_id,
            if identical || same_watcher {
                "http::client::send"
            } else if writes {
                "tool-stdin-writer::fail"
            } else {
                "tool-stdin-writer::finish"
            },
            ReplayAdmissionStage::BeforeScope,
        );
        executor.simulated_crash(&worker).await?;
        tokio::time::timeout(Duration::from_secs(30), first_wait.entered()).await?;
        tokio::time::timeout(Duration::from_secs(30), first_finish.entered()).await?;
        if same_watcher || identical {
            let mut completed = executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "http::client::send",
                ReplayAdmissionStage::BeforeScope,
            );
            first_finish.release();
            tokio::time::timeout(Duration::from_secs(30), completed.entered()).await?;
            first_finish = completed;
        }
        // The second operation must complete while the first cannot claim its Start.
        assert!(executor.instance_load_count(&worker.agent_id) > loads);
        first_finish.release();
        first_wait.release();
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                Vec::new(),
            )
            .await?;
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
    assert_eq!(entries.iter().filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::Start(start) if start.function_name == "golem::tool::host::tool-stdin-closed::wait"
    )).count(), if identical { 1 } else { 2 });
    if writes {
        assert_eq!(entries.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::Start(start) if start.function_name == "golem::tool::host::tool-stdin-writer::write"
        )).count(), 2);
    }
    if identical {
        let write_starts: Vec<_> = entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::tool::host::tool-stdin-writer::write" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect();
        // The checkpoint admits the second write only after the first has its End.
        assert!(entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::CompletionDiscarded(marker) if marker.start_index == write_starts[0]
        )));
        assert!(entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == write_starts[1]
        )));
    }
    drop(checkpoints);
    executor.delete_worker(&worker).await?;
    Ok(())
}

enum StdinRecoveryCase {
    Piped { cancel_read: bool },
    Direct,
    FailedReceipt,
    FailedReceiptWithoutTool,
}

async fn unread_stdin_reconstructs_before_downstream_reads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    case: StdinRecoveryCase,
) -> anyhow::Result<()> {
    let direct = !matches!(case, StdinRecoveryCase::Piped { .. });
    let no_tool = matches!(case, StdinRecoveryCase::FailedReceiptWithoutTool);
    let fail_receipt = matches!(
        case,
        StdinRecoveryCase::FailedReceipt | StdinRecoveryCase::FailedReceiptWithoutTool
    );
    const CAPACITY: u32 = 64;
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(|config| {
            config.limits.max_tool_attachment_bytes = CAPACITY as usize;
            config.retry.max_attempts = 0;
        })),
        ..Default::default()
    };
    let mut executor = start_with_overrides(deps, &context, overrides.clone()).await?;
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
    let agent = agent_key!("ToolStreamingCaller", "piped-unread");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain(checkpoints.agent_env("CALLER"))
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let write_function = if direct {
        "golem::tool::host::tool-stdin-writer::write"
    } else {
        "golem::tool::streams::tool-output-writer::write"
    };
    let failure_gate = fail_receipt.then(|| {
        executor.gate_next_oplog_function_end(
            &worker.agent_id,
            golem_common::model::oplog::host_functions::HostFunctionName::GolemToolStdinWrite,
            true,
        )
    });
    let mut election_gate = no_tool.then(|| {
        executor.gate_next_replay_access_admission(
            &worker.agent_id,
            "tool-stdin-writer::write",
            ReplayAdmissionStage::BeforeToolAttachmentFailureElection,
        )
    });
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        if no_tool {
            "fail_direct_stdin_without_tool"
        } else if fail_receipt {
            "drop_direct_stdin_write_and_spin"
        } else if direct {
            "recover_direct_stdin"
        } else {
            "recover_piped_unread_output"
        },
        if direct {
            data_value!()
        } else {
            data_value!(
                CAPACITY,
                matches!(case, StdinRecoveryCase::Piped { cancel_read: true })
            )
        },
    );
    if let Some((entered, release)) = failure_gate {
        let synchronize = async {
            if no_tool {
                tokio::time::timeout(Duration::from_secs(30), entered).await??;
                release.send(()).expect("failure receipt is retained");
                return Ok(());
            }
            let mut before = None;
            for _ in 0..2 {
                let checkpoint = tokio::time::timeout(Duration::from_secs(30), checkpoints.recv())
                    .await?
                    .expect("promise checkpoint server stopped");
                wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint)
                    .await?;
                if checkpoint.name == "direct-stdin-before-drop" {
                    before = Some(checkpoint);
                } else {
                    assert_eq!(checkpoint.name, "piped-sink-before-read");
                }
            }
            tokio::time::timeout(Duration::from_secs(30), entered).await??;
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor
                        .promise_id(&worker, before.expect("caller checkpoint").oplog_index)
                        .await?,
                    Vec::new(),
                )
                .await?;
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    executor.commit_oplog(&worker.agent_id).await?;
                    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                    if entries.iter().any(|entry| matches!(&entry.entry,
                        PublicOplogEntry::Log(log) if log.message.contains("direct-stdin-write-dropped")
                    )) {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            }).await??;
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
                result = tokio::time::timeout(Duration::from_secs(30), gate.entered()) => result?,
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(250), invocation.as_mut())
                    .await
                    .is_err(),
                "failed receipt must not bypass pending owner failure election"
            );
            election_gate.take().unwrap().release();
        }
        let error = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut())
            .await?
            .expect_err("failed stdin persistence must fail the primary");
        assert!(
            format!("{error:?}").contains("injected End append failure"),
            "{error:?}"
        );
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let write = entries
            .iter()
            .find_map(|entry| {
                matches!(&entry.entry,
                    PublicOplogEntry::Start(start) if start.function_name == write_function
                )
                .then_some(entry.oplog_index)
            })
            .expect("stdin write Start");
        assert!(
            !entries.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.start_index == write,
                PublicOplogEntry::Cancelled(cancel) => cancel.start_index == write,
                PublicOplogEntry::CompletionDelivered(marker) => marker.start_index == write,
                PublicOplogEntry::CompletionDiscarded(marker) => marker.start_index == write,
                _ => false,
            }),
            "failed acceptance must not publish a terminal or acknowledgment"
        );
        if let Some(active) = executor.active_entity_metadata(&worker.clone()).await {
            assert!(active.slots.iter().all(|slot| slot.invocations.is_empty()));
        }
        drop(checkpoints);
        executor.delete_worker(&worker).await?;
        return Ok(());
    }
    let synchronize = async {
        if matches!(case, StdinRecoveryCase::Piped { cancel_read: true }) {
            let checkpoint = tokio::time::timeout(Duration::from_secs(30), checkpoints.recv())
                .await?
                .expect("promise checkpoint server stopped");
            assert_eq!(checkpoint.name, "piped-before-cancel");
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint).await?;
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    executor.commit_oplog(&worker.agent_id).await?;
                    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                    let first_write = entries.iter().find(|entry| {
                        matches!(&entry.entry, PublicOplogEntry::Start(start)
                            if start.function_name == write_function)
                    });
                    if first_write.is_some_and(|write| {
                        entries.iter().any(|entry| {
                            matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(marker)
                                if marker.start_index == write.oplog_index)
                        })
                    }) {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                    Vec::new(),
                )
                .await?;
        }
        let mut held = Vec::new();
        for _ in 0..2 {
            let checkpoint = tokio::time::timeout(Duration::from_secs(30), checkpoints.recv())
                .await?
                .expect("promise checkpoint server stopped");
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint).await?;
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
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) if start.function_name == write_function => {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            writes.len(),
            3,
            "three chunks accepted before the sink reads"
        );
        for start in &writes {
            assert!(entries.iter().any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CompletionDelivered(marker) if marker.start_index == *start
            )));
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
        tokio::time::timeout(Duration::from_secs(30), regeneration.entered()).await?;
        assert!(executor.instance_load_count(&worker.agent_id) > loads);
        regeneration.release();
        let owner = worker.clone();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if executor.owner_replay_is_live(&owner).await? {
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        // Both promises remain unresolved while reconstruction reaches the live frontier.
        for checkpoint in held {
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                    Vec::new(),
                )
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
        [CAPACITY as usize; 3]
    };
    let expected: Vec<u8> = [0x13, 0xa7, 0x42]
        .into_iter()
        .zip(lengths)
        .flat_map(|(byte, length)| std::iter::repeat_n(byte, length))
        .collect();
    assert_eq!(output, expected);
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    if direct {
        use golem_common::model::durable_stream::StreamConsumerObservation;
        use golem_common::model::oplog::attachment::{
            ToolAttachmentReadObservation, ToolAttachmentSlot,
        };
        let stdin_reads = entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::ToolAttachmentRead(read) => {
                    let observation =
                        ToolAttachmentReadObservation::from_value(read.observation.value())
                            .expect("decode stdin observation");
                    (observation.attachment.slot == ToolAttachmentSlot::Stdin)
                        .then_some((observation, read.payload.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(stdin_reads.len(), 4, "three tool stdin chunks and EOF");
        for (ordinal, (read, payload)) in stdin_reads.iter().enumerate() {
            assert_eq!(read.ordinal, ordinal as u64);
            assert!(matches!(
                read.observation,
                StreamConsumerObservation::Guest {
                    parent_start_index: Some(_)
                }
            ));
            assert_eq!(
                payload.as_deref(),
                match ordinal {
                    0 => Some(&expected[..11]),
                    1 => Some(&expected[11..30]),
                    2 => Some(&expected[30..]),
                    _ => None,
                }
            );
        }
    } else {
        use golem_common::model::durable_stream::StreamConsumerObservation;
        use golem_common::model::oplog::attachment::ToolAttachmentReadObservation;
        let host_reads = entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::ToolAttachmentRead(read) => {
                    let observation =
                        ToolAttachmentReadObservation::from_value(read.observation.value())
                            .expect("decode pipe observation");
                    (observation.observation == StreamConsumerObservation::Host)
                        .then_some((observation, read.payload.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(host_reads.len(), 4, "three pipe input chunks and EOF");
        for (ordinal, (read, payload)) in host_reads.iter().enumerate() {
            assert_eq!(read.ordinal, ordinal as u64);
            assert_eq!(
                read.read_attempt_ordinal,
                ordinal as u64
                    + u64::from(matches!(
                        case,
                        StdinRecoveryCase::Piped { cancel_read: true }
                    )),
                "cancelled guest read consumes no value ordinal"
            );
            assert_eq!(
                payload.as_deref(),
                expected.chunks(CAPACITY as usize).nth(ordinal),
            );
        }
    }
    drop(executor);
    executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
    let _: String = executor
        .invoke_and_await_agent(&caller_component, &agent, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert!(executor.instance_load_count(&worker.agent_id) > 0);
    let replayed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        replayed
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::ToolAttachmentRead(_)))
            .count(),
        entries
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::ToolAttachmentRead(_)))
            .count(),
        "completed replay must reuse stdin and stdout observations"
    );
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::tool::streams::tool-output-writer::write"
                        || (direct && start.function_name == write_function)
            ))
            .count(),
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
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(|config| {
            config.limits.max_tool_attachment_bytes = 4096;
            config.retry.max_attempts = 0;
        })),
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
    let agent = agent_key!("ToolStreamingCaller", "one-chunk-capacity");
    let worker = executor
        .start_agent(&caller_component.id, agent.clone())
        .await?;
    let result: StreamEvidence = executor
        .invoke_and_await_agent(
            &caller_component,
            &agent,
            "collect",
            data_value!("large", Vec::<u8>::new(), 1_u32),
        )
        .await?
        .into_typed()?;
    let expected: Vec<u8> = (0..512_u32)
        .flat_map(|index| std::iter::repeat_n((index % 251) as u8, 4096))
        .collect();
    assert_eq!(result.output, expected);
    assert_eq!(result.completion, "ok");
    assert!(!result.output_closed);
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
    let _: String = executor
        .invoke_and_await_agent(&caller_component, &agent, "replay_probe", data_value!())
        .await?
        .into_typed()?;
    assert!(executor.instance_load_count(&worker.agent_id) > 0);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::tool::streams::tool-output-writer::write"
            ))
            .count(),
        512,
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
    use golem_common::model::oplog::attachment::{
        ToolAttachmentReadObservation, ToolAttachmentSlot,
    };

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.limits.max_tool_attachment_bytes = 4096;
                config.retry.max_attempts = 0;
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
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent = agent_key!("ToolStreamingCaller", "crash-while-consumed");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints.agent_env("CALLER"),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "collect",
        data_value!("large", Vec::<u8>::new(), 1_u32),
    );
    tokio::pin!(invocation);
    let crashes = async {
        for chunks_before_crash in [16, 128, 320] {
            let checkpoint = checkpoints
                .reach(&format!("large-output-consumed-{chunks_before_crash}"))
                .await?;
            wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint).await?;
            // The paused consumer leaves the producer in a write without an End.
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    executor.commit_oplog(&worker.agent_id).await?;
                    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                    let ended = entries
                        .iter()
                        .filter_map(|entry| match &entry.entry {
                            PublicOplogEntry::End(end) => Some(end.start_index),
                            _ => None,
                        })
                        .collect::<BTreeSet<_>>();
                    if entries.iter().any(|entry| {
                        matches!(
                            &entry.entry,
                            PublicOplogEntry::Start(start)
                                if start.function_name
                                    == "golem::tool::streams::tool-output-writer::write"
                        ) && !ended.contains(&entry.oplog_index)
                    }) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            executor.simulated_crash(&worker).await?;
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                    Vec::new(),
                )
                .await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result = invocation.as_mut() => panic!("the stream finished before the last crash: {result:?}"),
        crashed = crashes => crashed?,
    }
    let result: StreamEvidence = tokio::time::timeout(Duration::from_secs(120), invocation)
        .await??
        .into_typed()?;
    let expected: Vec<u8> = (0..512_u32)
        .flat_map(|index| std::iter::repeat_n((index % 251) as u8, 4096))
        .collect();
    assert_eq!(result.output.len(), expected.len());
    assert!(
        result.output == expected,
        "every chunk is delivered once and in order"
    );
    assert_eq!(result.completion, "ok");

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::tool::streams::tool-output-writer::write"
            ))
            .count(),
        512,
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
    const WAIT: &str = "golem::tool::host::tool-stdin-closed::wait";
    const CHECKPOINT: &str = "nested-stdin-closed-wait-pending";

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_agent_sockets(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(environment_state.clone()),
            configure: Some(Arc::new(|config| {
                config.retry.max_attempts = 0;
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
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let agent = agent_key!("ToolStreamingCaller", "crash-in-stdin-closed-wait");
    let worker = executor
        .start_agent_with(
            &caller_component.id,
            agent.clone(),
            checkpoints.agent_env("PROVIDER"),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent,
        "collect",
        data_value!("nested-open-stdin-wait", Vec::<u8>::new(), 1_u32),
    );
    tokio::pin!(invocation);
    let crash = async {
        let held = checkpoints.reach(CHECKPOINT).await?;
        // Crash only inside the window: the entity's wait has a committed Start and no End.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                executor.commit_oplog(&worker.agent_id).await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let ended = entries
                    .iter()
                    .filter_map(|entry| match &entry.entry {
                        PublicOplogEntry::End(end) => Some(end.start_index),
                        _ => None,
                    })
                    .collect::<BTreeSet<_>>();
                if entries.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::Start(start) if start.function_name == WAIT
                    ) && !ended.contains(&entry.oplog_index)
                }) {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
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
    let result: StreamEvidence = tokio::time::timeout(Duration::from_secs(120), invocation)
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
    retained_tool_output_fork(last_unique_id, deps, provider, caller, false, (None, None)).await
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
    retained_tool_output_fork(last_unique_id, deps, provider, caller, true, (None, None)).await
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
    for routes in [
        (Some(false), Some(false)),
        (Some(true), Some(true)),
        (None, Some(false)),
        (None, Some(true)),
        (Some(false), None),
        (Some(true), None),
    ] {
        retained_tool_output_fork(last_unique_id, deps, provider, caller, true, routes).await?;
    }
    Ok(())
}

async fn retained_tool_output_fork(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    reobserve: bool,
    routes: (Option<bool>, Option<bool>),
) -> anyhow::Result<()> {
    use crate::fork::start_with_local_resume_and;
    use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};
    use golem_common::model::durable_stream::StreamConsumerObservation;
    use golem_common::model::oplog::attachment::ToolAttachmentReadObservation;
    use golem_common::model::oplog::{OplogEntry, OplogPayload};

    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(|config| {
            config.retry.max_attempts = 0;
            config.oplog.default_snapshotting =
                golem_worker_executor::services::golem_config::SnapshotPolicy::Disabled;
            config.oplog.max_payload_size = 1;
        })),
        ..Default::default()
    };
    let executor = start_with_local_resume_and(deps, &context, overrides.clone()).await?;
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
    let parent_name = agent_key!("ToolStreamingCaller", "retained-output-fork-parent");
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
            matches!(
                read.observation,
                StreamConsumerObservation::Guest {
                    parent_start_index: None
                }
            )
            .then_some(read.attachment)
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
        let (consume_method, consume_params) = consumption(routes.0);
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

    let executor = start_with_local_resume_and(deps, &context, overrides.clone()).await?;
    assert_eq!(executor.instance_load_count(&child.agent_id), 0);
    let (consume_method, consume_params) = consumption(routes.1);
    let bytes: Vec<u8> = crate::agent::invoke_and_await_agent_by_id(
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
    let _: String = crate::agent::invoke_and_await_agent_by_id(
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
    let reads = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::ToolAttachmentRead(read) => {
                let observation =
                    ToolAttachmentReadObservation::from_value(read.observation.value())
                        .expect("attachment observation");
                (observation.attachment == source_attachment).then_some((
                    entry.oplog_index,
                    observation,
                    read.payload.clone(),
                ))
            }
            _ => None,
        })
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
            .map(|(_, _, payload)| payload.clone())
            .collect::<Vec<_>>(),
        vec![
            Some(b"marker:".to_vec()),
            Some(vec![0, 255, 19]),
            Some(b"retained-tail".to_vec()),
            None,
        ]
    );
    for (ordinal, (_, read, _)) in reads.iter().take(4).enumerate() {
        assert_eq!(read.ordinal, ordinal as u64);
        assert_eq!(read.attachment, reads[0].1.attachment);
        assert!(read.reobserves.is_none());
        assert_eq!(
            read.observation,
            if ordinal != 0 && routes.0.is_some() {
                StreamConsumerObservation::Host
            } else {
                StreamConsumerObservation::Guest {
                    parent_start_index: None,
                }
            }
        );
        assert_eq!(
            read.read_attempt_ordinal,
            ordinal as u64 + u64::from(ordinal != 0 && routes.0 == Some(true))
        );
    }
    for ((_, read, payload), (original_index, original, _)) in
        reads.iter().skip(4).zip(reads.iter().skip(1))
    {
        assert_eq!(read.reobserves, Some(*original_index));
        assert_eq!(read.attachment, original.attachment);
        assert_eq!(read.logical_invocation, original.logical_invocation);
        assert_eq!(read.ordinal, original.ordinal);
        assert_eq!(read.outcome, original.outcome);
        assert_eq!(
            read.observation,
            if routes.1.is_some() {
                StreamConsumerObservation::Host
            } else {
                StreamConsumerObservation::Guest {
                    parent_start_index: None,
                }
            }
        );
        assert_eq!(
            read.read_attempt_ordinal,
            read.ordinal + u64::from(routes.1 == Some(true))
        );
        assert!(
            payload.is_none(),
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
    use golem_common::model::durable_stream::StreamConsumerObservation;
    use golem_common::model::oplog::attachment::ToolAttachmentReadObservation;

    let primary_reads = |entries: &[PublicOplogEntryWithIndex]| {
        entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::ToolAttachmentRead(read) => {
                    let observation =
                        ToolAttachmentReadObservation::from_value(read.observation.value())
                            .expect("decode attachment observation");
                    matches!(
                        observation.observation,
                        StreamConsumerObservation::Guest {
                            parent_start_index: None
                        }
                    )
                    .then_some((observation, read.payload.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(environment_state.clone()),
        configure: Some(Arc::new(move |config| {
            config.retry.max_attempts = 0;
            if snapshots {
                config.oplog.default_snapshotting =
                    golem_worker_executor::services::golem_config::SnapshotPolicy::EveryNInvocation {
                        count: 1,
                    };
            }
        })),
        ..Default::default()
    };
    let mut executor = start_with_overrides(deps, &context, overrides.clone()).await?;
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
    for (cancel_read, cancel_ready, cancel_positive) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        for crash_before_read in [false, true] {
            let agent = agent_key!(
                "ToolStreamingCaller",
                format!(
                    "retained-output-{cancel_read}-{cancel_ready}-{cancel_positive}-{crash_before_read}"
                )
            );
            let worker = executor
                .start_agent_with(
                    &caller_component.id,
                    agent.clone(),
                    checkpoints.agent_env("CALLER"),
                    Vec::new(),
                )
                .await?;
            let invocation = executor.invoke_and_await_agent(
                &caller_component,
                &agent,
                "retain_tool_output",
                data_value!(cancel_read, cancel_ready, cancel_positive),
            );
            let synchronize = async {
                if cancel_positive {
                    let checkpoint = checkpoints
                        .reach("retained-output-before-positive-cancel")
                        .await?;
                    wait_for_promise_checkpoint_to_await(&executor, &worker.agent_id, &checkpoint)
                        .await?;
                    tokio::time::timeout(Duration::from_secs(30), async {
                        loop {
                            executor.commit_oplog(&worker.agent_id).await?;
                            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                            let reads = primary_reads(&entries);
                            if reads.len() == 2 {
                                assert_eq!(reads[1].1, Some(vec![0, 255, 19]));
                                break Ok::<_, anyhow::Error>(());
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await??;
                    let loads = executor.instance_load_count(&worker.agent_id);
                    if crash_before_read {
                        executor.simulated_crash(&worker).await?;
                    }
                    executor
                        .complete_promise(
                            &executor.context.default_environment_id,
                            &executor.promise_id(&worker, checkpoint.oplog_index).await?,
                            Vec::new(),
                        )
                        .await?;
                    if crash_before_read {
                        tokio::time::timeout(Duration::from_secs(30), async {
                            while executor.instance_load_count(&worker.agent_id) == loads {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        })
                        .await?;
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
            assert_eq!(reads[0].1.as_deref(), Some(b"marker:".as_slice()));
            if snapshots {
                executor
                    .invoke_and_await_agent(
                        &caller_component,
                        &agent,
                        "replay_probe",
                        data_value!(),
                    )
                    .await?;
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                assert!(
                    !entries.iter().any(|entry| {
                        entry.oplog_index > reads[0].0.attachment.creation_start
                            && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
                    }),
                    "an unread attachment must prevent a snapshot from cutting its constructor"
                );
            }
            if crash_before_read {
                drop(executor);
                executor = start_with_overrides(deps, &context, overrides.clone()).await?;
                assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
            }
            let bytes: Vec<u8> = executor
                .invoke_and_await_agent(
                    &caller_component,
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
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                        if entries.iter().any(|entry| {
                            entry.oplog_index > reads[0].0.attachment.creation_start
                                && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
                        }) {
                            break Ok::<_, anyhow::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await??;
            }
            drop(executor);
            executor = start_with_overrides(deps, &context, overrides.clone()).await?;
            assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
            let _: String = executor
                .invoke_and_await_agent(&caller_component, &agent, "replay_probe", data_value!())
                .await?
                .into_typed()?;
            assert!(executor.instance_load_count(&worker.agent_id) > 0);
            let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert_eq!(oplog.iter().filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Start(params)
                    if params.function_name == "golem::tool::streams::tool-output-writer::write"
            )).count(), 3, "reconstruction must retain the original output writes");
            let reads = primary_reads(&oplog);
            assert_eq!(reads.len(), 4, "three consumed chunks and one EOF");
            assert_eq!(
                reads.iter().map(|read| read.1.clone()).collect::<Vec<_>>(),
                vec![
                    Some(b"marker:".to_vec()),
                    Some(vec![0, 255, 19]),
                    Some(b"retained-tail".to_vec()),
                    None,
                ]
            );
            for (ordinal, (read, _)) in reads.iter().enumerate() {
                assert_eq!(read.ordinal, ordinal as u64);
                assert_eq!(read.logical_invocation, reads[0].0.logical_invocation);
                assert!(read.reobserves.is_none());
            }
            executor.delete_worker(&worker).await?;
        }
    }
    for crash_before_eof in [false, true] {
        let agent = agent_key!(
            "ToolStreamingCaller",
            format!("retained-error-{crash_before_eof}")
        );
        let worker = executor
            .start_agent(&caller_component.id, agent.clone())
            .await?;
        executor
            .invoke_and_await_agent(
                &caller_component,
                &agent,
                "retain_failed_tool_output",
                data_value!(),
            )
            .await?;
        if crash_before_eof {
            drop(executor);
            executor = start_with_overrides(deps, &context, overrides.clone()).await?;
            assert_eq!(executor.instance_load_count(&worker.agent_id), 0);
        }
        let bytes: Vec<u8> = executor
            .invoke_and_await_agent(
                &caller_component,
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
        use golem_common::model::oplog::attachment::ToolAttachmentReadOutcome;
        assert_eq!(
            reads
                .iter()
                .filter(|(read, _)| matches!(read.outcome, ToolAttachmentReadOutcome::Error { .. }))
                .count(),
            1
        );
        assert!(matches!(
            reads.last().unwrap().0.outcome,
            ToolAttachmentReadOutcome::Eof { .. }
        ));
        executor.delete_worker(&worker).await?;
    }
    if snapshots {
        let agent = agent_key!("ToolStreamingCaller", "retained-stdin-closed");
        let worker = executor
            .start_agent(&caller_component.id, agent.clone())
            .await?;
        executor
            .invoke_and_await_agent(
                &caller_component,
                &agent,
                "retain_stdin_closed",
                data_value!(),
            )
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let constructor = entries
            .iter()
            .find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::tool::host::create-stdin")
                .then_some(entry.oplog_index)
            })
            .expect("stdin constructor");
        for method in ["replay_probe", "wait_retained_stdin_closed"] {
            let result: String = executor
                .invoke_and_await_agent(&caller_component, &agent, method, data_value!())
                .await?
                .into_typed()?;
            if method == "wait_retained_stdin_closed" {
                assert_eq!(
                    result,
                    "ByteStreamCloseCause::Failed(ByteStreamFailure::Abandoned)"
                );
                executor
                    .invoke_and_await_agent(
                        &caller_component,
                        &agent,
                        "replay_probe",
                        data_value!(),
                    )
                    .await?;
            }
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert!(
                !entries.iter().any(|entry| entry.oplog_index > constructor
                    && matches!(entry.entry, PublicOplogEntry::Snapshot(_))),
                "a retained closure watcher must prevent snapshots even after it resolves"
            );
            drop(executor);
            executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        }
        executor
            .invoke_and_await_agent(
                &caller_component,
                &agent,
                "drop_retained_stdin_closed",
                data_value!(),
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                if entries.iter().any(|entry| {
                    entry.oplog_index > constructor
                        && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
                }) {
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        executor.delete_worker(&worker).await?;
    }
    assert!(
        checkpoints.try_next().is_none(),
        "replay must not repeat checkpoint HTTP effects"
    );
    drop(checkpoints);
    Ok(())
}

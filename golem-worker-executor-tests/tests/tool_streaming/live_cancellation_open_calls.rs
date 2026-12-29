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

//! Live cancellation of a Wasm tool body that holds an open call: the caller gets the cancelled
//! result while the call is still in flight.

use super::support::{
    CALLER_AGENT_TYPE, ENTITY_INVOKE_FN, HeldWebSocketPeer, RESTART_CALL_TIMEOUT,
    RustProviderFixture, assert_cancelled_open_call_history, assert_no_error_entries,
    nearest_entity_body, reach_awaiting_promise, start_held_websocket_peer,
    wait_for_promise_checkpoint_to_await,
};
use super::*;
use crate::non_serial::await_settled;
use golem_common::model::PromiseId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::oplog::{HostRequest, OplogPayload};
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_test_framework::dsl::poll_until;
use golem_test_framework::oplog::{Calls, OplogRules, OplogView, Terminals};
use golem_worker_executor_test_utils::Teardown;
use test_r::test;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;

/// The caller agent type that is not serial; its tool call bodies are tasks of its busy period.
const CONCURRENT_CALLER_AGENT_TYPE: &str = "ConcurrentStreamingCaller";

/// The host function whose request-body transmission stays open in the tool body.
const BODY_TRANSMISSION_FN: &str = "http::types::request::body-transmission";

/// The host function of the caller's WebSocket receive after the cancelled tool call.
const CALLER_RECEIVE_FN: &str = "golem:websocket/client::receive-with-timeout";

/// What `cancel_run_then_receive` returns when the caller cancelled the held body.
const CANCELLED_RESULT: &str =
    "open-call-held:Err(RpcError::Cancelled(\"tool invocation cancelled\")):None";

/// How often the test reads the oplog while it waits for the open call.
const OPEN_CALL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The peer of [`start_held_http_peer`]. Dropping `_server` stops the peer.
struct HeldHttpPeer {
    port: u16,
    /// The number of accepted connections.
    requests: Arc<AtomicUsize>,
    _server: AbortOnDropHandle<()>,
}

/// Accepts TCP connections, answers each request at once with the headers of a chunked `200`
/// response, then reads everything the client sends and never sends a body or finishes.
async fn start_held_http_peer() -> HeldHttpPeer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind held HTTP peer");
    let port = listener.local_addr().expect("held HTTP address").port();
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = connections.clone();
    let peer = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut held = tokio::task::JoinSet::new();
        loop {
            let (mut socket, _) = listener.accept().await.expect("accept a held request");
            accepted.fetch_add(1, Ordering::SeqCst);
            held.spawn(async move {
                let mut buffer = [0u8; 4096];
                if socket.read(&mut buffer).await.is_ok_and(|read| read > 0) {
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
                        .await;
                }
                while socket.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
            });
        }
    }));
    HeldHttpPeer {
        port,
        requests: connections,
        _server: peer,
    }
}

/// A call in flight under a tool body: the body's entity `Start` and the call's `Start`.
#[derive(Debug, Clone, Copy)]
struct OpenCall {
    body: OplogIndex,
    call: OplogIndex,
}

/// A caller agent whose tool body ran the provider `mode` through `cancel_run_then_receive` and
/// was cancelled live once it waited at its `open-call-held` checkpoint, while its `open_call`
/// was in flight.
struct CancelledBody {
    fixture: RustProviderFixture,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    result: String,
    open_call: OpenCall,
    http_peer: HeldHttpPeer,
    _websocket_peer: HeldWebSocketPeer,
}

/// A caller agent whose tool body runs the provider `mode` through `cancel_run_then_receive`
/// under `key` and waits at its `open-call-held` checkpoint `promise`, while its `open_call` is
/// in flight. `invocation` is the test's task of the caller invocation.
struct OpenBody {
    fixture: RustProviderFixture,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    key: IdempotencyKey,
    promise: PromiseId,
    websocket_url: String,
    invocation: JoinHandle<anyhow::Result<String>>,
    open_call: OpenCall,
    checkpoints: PromiseCheckpointServer,
    http_peer: HeldHttpPeer,
    websocket_peer: HeldWebSocketPeer,
}

async fn cancel_body_with_open_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    agent_type: &str,
    mode: &str,
    open_function: &str,
) -> anyhow::Result<CancelledBody> {
    let open = open_body_with_open_call(
        last_unique_id,
        deps,
        provider,
        caller,
        agent_type,
        mode,
        open_function,
        TestExecutorOverrides::default(),
    )
    .await?;
    open.fixture
        .executor
        .complete_promise(&open.worker_id.environment_id, &open.promise, vec![])
        .await?;
    let result = within(
        RESTART_CALL_TIMEOUT,
        "the cancelled tool call to return its result",
        open.invocation,
    )
    .await???;
    drop(open.checkpoints);
    Ok(CancelledBody {
        fixture: open.fixture,
        agent_id: open.agent_id,
        worker_id: open.worker_id,
        result,
        open_call: open.open_call,
        http_peer: open.http_peer,
        _websocket_peer: open.websocket_peer,
    })
}

#[allow(clippy::too_many_arguments)]
async fn open_body_with_open_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    agent_type: &str,
    mode: &str,
    open_function: &str,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<OpenBody> {
    let websocket_peer = start_held_websocket_peer().await;
    let http_peer = start_held_http_peer().await;
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        overrides.with_agent_sockets(),
    )
    .await?;
    fixture.deploy(fixture.provider_deployment_bound_to(agent_type));
    let executor = &fixture.executor;
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let agent_id = agent_key!(agent_type, mode);
    let worker_id = executor
        .start_agent_with(
            &fixture.caller.id,
            agent_id.clone(),
            checkpoints
                .agent_env("PROVIDER")
                .into_iter()
                .chain([
                    (
                        "WEBSOCKET_HOLD_PORT".to_string(),
                        websocket_peer.port.to_string(),
                    ),
                    ("HTTP_HOLD_PORT".to_string(), http_peer.port.to_string()),
                ])
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let websocket_url = format!("ws://127.0.0.1:{}/marker", websocket_peer.port);
    let call_executor = executor.clone();
    let call_component = fixture.caller.clone();
    let call_agent = agent_id.clone();
    let call_key = key.clone();
    let call_mode = mode.to_string();
    let call_url = websocket_url.clone();
    let invocation = tokio::spawn(async move {
        call_executor
            .invoke_and_await_agent_with_key(
                &call_component,
                &call_agent,
                &call_key,
                "cancel_run_then_receive",
                data_value!(call_mode, call_url),
            )
            .await?
            .into_typed::<String>()
    });

    let checkpoint = checkpoints.reach("open-call-held").await?;
    wait_for_promise_checkpoint_to_await(executor, &worker_id.agent_id, &checkpoint).await?;
    let open_call =
        await_open_call(executor, &worker_id, checkpoint.oplog_index, open_function).await?;
    let promise = executor
        .promise_id(&worker_id, checkpoint.oplog_index)
        .await?;
    Ok(OpenBody {
        fixture,
        agent_id,
        worker_id,
        key,
        promise,
        websocket_url,
        invocation,
        open_call,
        checkpoints,
        http_peer,
        websocket_peer,
    })
}

/// Waits until a `Start` of `open_function` without a terminal is recorded under the tool body
/// that holds the checkpoint at `checkpoint`.
async fn await_open_call(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    checkpoint: OplogIndex,
    open_function: &str,
) -> anyhow::Result<OpenCall> {
    poll_until(
        SETTLE_TIMEOUT,
        OPEN_CALL_POLL_INTERVAL,
        format!("a {open_function} in flight under the tool body"),
        || async move {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            let body = nearest_entity_body(&oplog, checkpoint)
                .expect("the checkpoint runs in the tool body");
            let open = oplog
                .starts_of(open_function)
                .into_iter()
                .filter(|entry| {
                    nearest_entity_body(&oplog, entry.oplog_index) == Some(body)
                        && oplog.call(entry.oplog_index).terminal_count() == 0
                })
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            match open.as_slice() {
                [] => Ok(Err(format!("no open {open_function} yet"))),
                [call] => Ok(Ok(OpenCall { body, call: *call })),
                _ => anyhow::bail!("expected one {open_function} in flight: {open:?}"),
            }
        },
    )
    .await
}

/// A Wasm tool body sends a request to a peer that answers with headers and then holds the
/// connection, keeps the request body open, and is cancelled by its caller after its first stdout
/// chunk. The request-body transmission is still in flight: its result can arrive only when the
/// guest drops its writer, so cancellation must not wait for the transmission. The transmission's
/// `LeaveIncompleteOnDrop` `Start` stays incomplete or records successful upload completion
/// during cleanup before the body's cancelled End. Two restarts replay the settled history
/// without sending the request again, and a fresh invocation runs live after each restart.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn live_cancellation_of_a_wasm_tool_body_with_an_open_request_body_transmission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    open_request_body_transmission_is_cancelled(
        last_unique_id,
        deps,
        provider,
        caller,
        CALLER_AGENT_TYPE,
    )
    .await
}

/// The same cancellation on a caller that is not serial, where the tool call's body is a task of
/// the caller's busy period.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn live_cancellation_of_a_wasm_tool_body_with_an_open_request_body_transmission_on_an_agent_that_is_not_serial(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    open_request_body_transmission_is_cancelled(
        last_unique_id,
        deps,
        provider,
        caller,
        CONCURRENT_CALLER_AGENT_TYPE,
    )
    .await
}

async fn open_request_body_transmission_is_cancelled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    agent_type: &str,
) -> anyhow::Result<()> {
    let cancelled = cancel_body_with_open_call(
        last_unique_id,
        deps,
        provider,
        caller,
        agent_type,
        "open-transmit-wait",
        BODY_TRANSMISSION_FN,
    )
    .await?;
    assert_eq!(cancelled.result, CANCELLED_RESULT);
    let live = assert_the_cancellation_did_not_wait_for_the_transmission(&cancelled).await?;
    let cancelled = replay_the_cancelled_body_after_restarts(cancelled, live).await?;
    cancelled
        .fixture
        .executor
        .delete_worker(&cancelled.worker_id)
        .await?;
    Ok(())
}

/// The cancellation does not wait for the open transmission: the body's cancelled `End`
/// follows the transmission's `Start`, the caller's invocation finishes after it, and the request
/// was sent once. The caller dropped its call, so its receive does not wait for the body's `End`.
/// Returns the live oplog.
async fn assert_the_cancellation_did_not_wait_for_the_transmission(
    cancelled: &CancelledBody,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    let OpenCall {
        body,
        call: open_call,
    } = cancelled.open_call;
    let live = cancelled
        .fixture
        .executor
        .get_oplog(&cancelled.worker_id, OplogIndex::INITIAL)
        .await?;
    let body_end = assert_cancelled_open_call_history(&live, body, open_call, true);
    assert!(
        !live.starts_of(CALLER_RECEIVE_FN).is_empty(),
        "the caller's receive is recorded"
    );
    let caller_finished = live
        .iter()
        .rev()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .map(|entry| entry.oplog_index)
        .expect("the caller's invocation finished");
    assert!(
        open_call < body_end && body_end < caller_finished,
        "the caller's invocation finishes at {caller_finished} after the body's End at \
         {body_end}, which follows the body's open transmission at {open_call}"
    );
    assert_eq!(cancelled.http_peer.requests.load(Ordering::SeqCst), 1);
    Ok(live)
}

/// Two restarts replay the settled history `live` without sending the request again, and a
/// fresh invocation runs live after each restart.
async fn replay_the_cancelled_body_after_restarts(
    mut cancelled: CancelledBody,
    live: Vec<PublicOplogEntryWithIndex>,
) -> anyhow::Result<CancelledBody> {
    let OpenCall {
        body,
        call: open_call,
    } = cancelled.open_call;
    let mut history = live;
    for restart in 1..=2 {
        cancelled.fixture.executor = cancelled.fixture.executor.restart(Teardown::Drop).await?;
        let executor = &cancelled.fixture.executor;
        let probe: String = within(
            RESTART_CALL_TIMEOUT,
            format!("the fresh invocation to complete (restart {restart})"),
            executor.invoke_and_await_agent(
                &cancelled.fixture.caller,
                &cancelled.agent_id,
                "replay_probe",
                data_value!(),
            ),
        )
        .await??
        .into_typed()?;
        assert_eq!(probe, "replayed");
        let oplog = executor
            .get_oplog(&cancelled.worker_id, OplogIndex::INITIAL)
            .await?;
        let fresh = history.len();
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
        assert_no_error_entries(&oplog, &format!("the replay (restart {restart})"));
        assert_cancelled_open_call_history(&oplog, body, open_call, true);
        assert_eq!(
            cancelled.http_peer.requests.load(Ordering::SeqCst),
            1,
            "replaying the cancelled body sent the held request again (restart {restart})"
        );
        history = oplog;
    }
    Ok(cancelled)
}

/// A Wasm tool body holds a nested tool call whose stdin stays open and is cancelled by its
/// caller after its first stdout chunk. The parent returns cancellation and drops its nested
/// call, which requests the child's cancellation. The child ignores the request; dropping its
/// stdin lets it complete normally after the test saw the request. No Start remains without a
/// terminal.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn live_cancellation_of_a_wasm_tool_body_with_an_open_nested_invoke(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut open = open_body_with_open_call(
        last_unique_id,
        deps,
        provider,
        caller,
        CALLER_AGENT_TYPE,
        "open-nested-invoke-wait",
        ENTITY_INVOKE_FN,
        TestExecutorOverrides::default(),
    )
    .await?;
    let executor = open.fixture.executor.clone();
    let worker_id = open.worker_id.clone();
    let OpenCall { body, call: nested } = open.open_call;
    executor
        .complete_promise(&worker_id.environment_id, &open.promise, vec![])
        .await?;
    // The child holds after its stdin closed, so the parent's drop finds it running.
    let child = reach_awaiting_promise(
        &mut open.checkpoints,
        &executor,
        &worker_id.agent_id,
        "open-call-child-held",
    )
    .await?;
    poll_until(
        SETTLE_TIMEOUT,
        OPEN_CALL_POLL_INTERVAL,
        "the cancellation request of the dropped child",
        || {
            let executor = &executor;
            let worker_id = &worker_id;
            async move {
                executor.commit_oplog(&worker_id.agent_id).await?;
                let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
                let requested = oplog.count_of(|entry| {
                    matches!(entry,
                        PublicOplogEntry::InvocationCancelRequested(request)
                            if request.entity_parent_start_index == Some(nested)
                    )
                }) > 0;
                Ok(if requested {
                    Ok(())
                } else {
                    Err("no request yet".to_string())
                })
            }
        },
    )
    .await?;
    executor
        .complete_promise(
            &worker_id.environment_id,
            &executor.promise_id(&worker_id, child.oplog_index).await?,
            vec![],
        )
        .await?;
    let result = within(
        RESTART_CALL_TIMEOUT,
        "the cancelled tool call to return its result",
        open.invocation,
    )
    .await???;
    assert_eq!(result, CANCELLED_RESULT);
    poll_until(
        SETTLE_TIMEOUT,
        OPEN_CALL_POLL_INTERVAL,
        "the terminal of the child",
        || {
            let executor = &executor;
            let worker_id = &worker_id;
            async move {
                executor.commit_oplog(&worker_id.agent_id).await?;
                let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
                Ok(if oplog.call(nested).terminal_count() > 0 {
                    Ok(())
                } else {
                    Err("the child has no terminal yet".to_string())
                })
            }
        },
    )
    .await?;
    let live = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let body_call = live.call(body);
    assert!(
        body_call.ends.len() == 1 && body_call.cancellations.is_empty(),
        "the cooperative body at {body} has one terminal, an End: {body_call:?}"
    );
    let terminal = body_call.end_response::<PublicToolOperationTerminal>()?;
    assert!(
        matches!(terminal.result, Err(SerializableToolRpcError::Cancelled)),
        "the cooperative body at {body} returns cancellation: {terminal:?}"
    );
    let nested_call = live.call(nested);
    assert!(
        nested_call.ends.len() == 1 && nested_call.cancellations.is_empty(),
        "the child at {nested} ignores the request and completes normally: {nested_call:?}"
    );
    let terminal = nested_call.end_response::<PublicToolOperationTerminal>()?;
    let result = terminal.result.expect("the child succeeds");
    let result = result
        .result
        .expect("nested stream summary")
        .into_typed()
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        result.value(),
        &SchemaValue::Record {
            fields: vec![
                SchemaValue::U32(1),
                SchemaValue::U64(4),
                SchemaValue::Bool(true)
            ],
        },
    );
    assert_eq!(
        live.count_of(|entry| matches!(entry,
            PublicOplogEntry::InvocationCancelRequested(request)
                if request.entity_parent_start_index == Some(nested)
        )),
        1,
        "the parent's drop of its nested call requests the child's cancellation once"
    );
    OplogRules::of(&live)
        .calls(Calls::all())
        .each_has(Terminals::at_least(1))
        .check();
    executor.delete_worker(&worker_id).await?;
    Ok(())
}

/// A Wasm tool body holds an open request-body transmission when the executor crashes. The
/// replay publishes the body live at the transmission's incomplete `Start`, and the caller then
/// cancels it after its first stdout chunk. The re-executed transmission's wait must end on the
/// cancellation as a live one does: the original invocation gets the cancelled result, the
/// transmission is incomplete or completes successfully during writer cleanup, and the request
/// is not sent again.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn cancelling_a_replayed_body_cancels_its_open_request_body_transmission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let open = open_body_with_open_call(
        last_unique_id,
        deps,
        provider,
        caller,
        CALLER_AGENT_TYPE,
        "open-transmit-wait",
        BODY_TRANSMISSION_FN,
        TestExecutorOverrides::configured(|config| config.oplog.max_payload_size = 1),
    )
    .await?;
    let executor = &open.fixture.executor;
    let live = executor
        .get_oplog(&open.worker_id, OplogIndex::INITIAL)
        .await?;
    let observers = live
        .starts_of("golem::tool::internal::await-invoke-results")
        .into_iter()
        .filter(|entry| live.call(entry.oplog_index).terminal_count() == 0)
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    let [observer] = observers.as_slice() else {
        anyhow::bail!("expected one pending tool-result observer: {observers:?}");
    };
    // Replay already has the Start. Only the external request needs storage during validation.
    let stored = executor.stored_oplog(&open.worker_id.agent_id).await;
    let OplogEntry::Start {
        request: Some(OplogPayload::External { payload_id, .. }),
        ..
    } = &stored[observer.previous().as_u64() as usize]
    else {
        anyhow::bail!("expected an external observer request at {observer}");
    };
    within(
        SETTLE_TIMEOUT,
        "simulated_crash to return",
        executor.simulated_crash(&open.worker_id),
    )
    .await??;
    open.invocation.abort();
    let mut claimed = executor.gate_next_replay_access_admission(
        &open.worker_id.agent_id,
        "await-invoke-results",
        ReplayAdmissionStage::AfterStart,
    );
    let replay = executor.invoke_and_await_agent_with_key(
        &open.fixture.caller,
        &open.agent_id,
        &open.key,
        "cancel_run_then_receive",
        data_value!("open-transmit-wait".to_string(), open.websocket_url.clone()),
    );
    tokio::pin!(replay);
    within(RESTART_CALL_TIMEOUT, "the replay observer to claim its Start", async {
        tokio::select! {
            result = &mut replay => anyhow::bail!("the invocation returned before the observer claim: {result:?}"),
            _ = claimed.entered() => Ok(()),
        }
    }).await??;
    let (validating, release_validation) =
        executor.gate_next_oplog_payload_read(&open.worker_id.agent_id, payload_id.clone());
    claimed.release();
    within(
        RESTART_CALL_TIMEOUT,
        "the observer request validation to wait on storage",
        validating,
    )
    .await??;
    executor
        .complete_promise(&open.worker_id.environment_id, &open.promise, vec![])
        .await?;
    let result: String = within(
        RESTART_CALL_TIMEOUT,
        "the original invocation to return its result after the crash",
        &mut replay,
    )
    .await??
    .into_typed()?;
    drop(release_validation);
    drop(open.checkpoints);
    assert_eq!(result, CANCELLED_RESULT);

    let oplog = executor
        .get_oplog(&open.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_no_error_entries(&oplog, "the replay");
    assert_cancelled_open_call_history(&oplog, open.open_call.body, open.open_call.call, true);
    assert_eq!(
        open.http_peer.requests.load(Ordering::SeqCst),
        1,
        "the replayed body sent the held request again"
    );
    executor.simulated_crash(&open.worker_id).await?;
    let probe: String = within(
        RESTART_CALL_TIMEOUT,
        "the fresh invocation to complete after replaying the repaired cancellation",
        executor.invoke_and_await_agent(
            &open.fixture.caller,
            &open.agent_id,
            "replay_probe",
            data_value!(),
        ),
    )
    .await??
    .into_typed()?;
    assert_eq!(probe, "replayed");
    let replayed = executor
        .get_oplog(&open.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_no_error_entries(&replayed, "replaying the repaired cancellation");
    assert_cancelled_open_call_history(&replayed, open.open_call.body, open.open_call.call, true);
    assert_eq!(
        open.http_peer.requests.load(Ordering::SeqCst),
        1,
        "replaying the repaired cancellation sent the held request again"
    );
    executor.delete_worker(&open.worker_id).await?;
    Ok(())
}

/// Alice's invocation of the streaming tool's caller called the tool, left a task that waits on
/// in-guest state, and settled.
struct ParkedEcho {
    fixture: RustProviderFixture,
    agent: ParsedAgentKey,
    owner: OwnedAgentId,
}

impl ParkedEcho {
    /// The task waits for `release` once it is woken, when `holds` is set.
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        holds: bool,
    ) -> anyhow::Result<(Self, Option<PromiseId>)> {
        let fixture = RustProviderFixture::start(
            deps,
            last_unique_id,
            provider,
            caller,
            TestExecutorOverrides::default(),
        )
        .await?;
        fixture.deploy(fixture.provider_deployment_bound_to(CONCURRENT_CALLER_AGENT_TYPE));
        let agent = agent_key!("ConcurrentStreamingCaller", "late-echo");
        let owner = fixture
            .executor
            .start_agent(&fixture.caller.id, agent.clone())
            .await?;
        let parked = Self {
            fixture,
            agent,
            owner,
        };
        let release = if holds {
            Some(parked.invoke("create_release", data_value!()).await?)
        } else {
            None
        };
        let early: String = parked
            .invoke("echo_and_leave_echo", data_value!(release.clone()))
            .await?;
        assert_eq!(early, "early");
        await_settled(
            &parked.fixture.executor,
            &parked.owner,
            "echo_and_leave_echo",
        )
        .await?;
        Ok((parked, release))
    }

    async fn invoke<T: FromSchema + Send>(
        &self,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<T> {
        self.fixture
            .executor
            .invoke_and_await_typed(&self.fixture.caller, &self.agent, method, params)
            .await
    }

    async fn wake(&self, wait: bool) -> anyhow::Result<()> {
        self.fixture
            .executor
            .invoke_and_await_agent(
                &self.fixture.caller,
                &self.agent,
                "wake_echo",
                data_value!(wait),
            )
            .await?;
        Ok(())
    }

    /// Waits until the task's tool call ended. Returns the number of invocations that had started
    /// and not settled at the `Start` of that call. It reads the oplog, so no invocation runs on
    /// the agent meanwhile.
    async fn unsettled_at_late_call(&self) -> anyhow::Result<usize> {
        let oplog = poll_until(
            SETTLE_TIMEOUT,
            OPEN_CALL_POLL_INTERVAL,
            "the end of the task's tool call".to_string(),
            || async {
                let executor = &self.fixture.executor;
                // No invocation commits the entries of the idle agent's work.
                executor.commit_oplog(&self.owner.agent_id).await?;
                let oplog = executor.get_oplog(&self.owner, OplogIndex::INITIAL).await?;
                let ended = oplog
                    .starts_of(ENTITY_INVOKE_FN)
                    .get(1)
                    .is_some_and(|late| oplog.call(late.oplog_index).terminal_count() == 1);
                Ok(if ended {
                    Ok(oplog)
                } else {
                    Err("no second call has ended".to_string())
                })
            },
        )
        .await?;
        let late = oplog.starts_of(ENTITY_INVOKE_FN)[1].oplog_index;
        let before = |kind: fn(&PublicOplogEntry) -> bool| {
            oplog
                .iter()
                .filter(|entry| entry.oplog_index < late && kind(&entry.entry))
                .count()
        };
        Ok(
            before(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
                - before(|entry| matches!(entry, PublicOplogEntry::AgentInvocationSettled(_))),
        )
    }

    /// Checks that the task's call is its own call: it got its own input and its own stream
    /// session. A real restart replays both calls.
    async fn assert_calls_are_distinct_and_replay(self) -> anyhow::Result<()> {
        // The end of the call in the oplog comes before the task saves the result.
        let echoes = poll_until(
            SETTLE_TIMEOUT,
            OPEN_CALL_POLL_INTERVAL,
            "the task to save the result of its tool call".to_string(),
            || async {
                let echoes: Vec<String> = self.invoke("late_echoes", data_value!()).await?;
                Ok(if echoes.is_empty() {
                    Err("no result is saved".to_string())
                } else {
                    Ok(echoes)
                })
            },
        )
        .await?;
        assert_eq!(echoes, ["late"]);
        let Self {
            fixture,
            agent,
            owner,
        } = self;
        let mut sessions = Vec::new();
        for entry in fixture.executor.stored_oplog(&owner.agent_id).await {
            if let OplogEntry::Start {
                function_name,
                request: Some(request),
                ..
            } = entry
                && function_name.to_string() == ENTITY_INVOKE_FN
                && let HostRequest::EntityInvocation(request) = fixture
                    .executor
                    .stored_payload(&owner.agent_id, request)
                    .await?
            {
                sessions.push(request.stream_session_idempotency_key);
            }
        }
        assert_eq!(sessions.len(), 2, "the agent called the tool twice");
        assert_ne!(
            sessions[0], sessions[1],
            "each call has a stream session of its own"
        );

        let executor = fixture.executor.restart(Teardown::Drop).await?;
        let replayed: Vec<String> = executor
            .invoke_and_await_typed(&fixture.caller, &agent, "late_echoes", data_value!())
            .await?;
        assert_eq!(replayed, ["late"]);
        Ok(())
    }
}

/// The woken task calls the tool while the invocation that woke it waits for it.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_tool_call_of_a_settled_invocations_task_beside_a_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (parked, _) = ParkedEcho::start(last_unique_id, deps, provider, caller, false).await?;
    parked.wake(true).await?;

    assert_eq!(
        parked.unsettled_at_late_call().await?,
        1,
        "the waker runs when the task calls the tool"
    );
    parked.assert_calls_are_distinct_and_replay().await
}

/// The woken task calls the tool after the invocation that woke it settled.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn a_tool_call_of_a_settled_invocations_task_while_no_invocation_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (parked, release) = ParkedEcho::start(last_unique_id, deps, provider, caller, true).await?;
    let release = release.expect("the task holds before its call");
    parked.wake(false).await?;
    await_settled(&parked.fixture.executor, &parked.owner, "wake_echo").await?;
    parked
        .fixture
        .executor
        .complete_promise(&parked.owner.environment_id, &release, vec![1])
        .await?;

    assert_eq!(
        parked.unsettled_at_late_call().await?,
        0,
        "no invocation runs when the task calls the tool"
    );
    parked.assert_calls_are_distinct_and_replay().await
}

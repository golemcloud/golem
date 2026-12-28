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

//! Outgoing HTTP from Go: a body transfer that fails is an error, not a short
//! body; and concurrent outgoing HTTP from goroutines. The concurrency test mirrors
//! `http::http_client_using_reqwest_async_parallel_replay`: sixteen goroutines
//! post at once, the server holds every response and releases them in reverse
//! order, so the sends overlap and complete out of initiation order in the
//! oplog. A restart then replays those interleaved records before a fresh
//! invocation runs live.

use super::go_agent;
use crate::Tracing;
use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use golem_common::data_value;
use golem_common::model::IdempotencyKey;
use golem_common::model::agent::OwnedAgentId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::SerializableP3HttpWriteOutcome;
use golem_common::model::oplog::{
    HostRequestP3HttpRequestBodyWrite, OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::schema::FromSchema;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, poll_until, within};
use golem_test_framework::local_http::{LocalHttpServer, RawHttpServer};
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, WorkerExecutorTestDependencies,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::spawn;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::Instrument;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// The goroutines of one `run-parallel` invocation, each posting one request.
const CONCURRENT_SENDS: u16 = 16;
/// The host function of an outbound HTTP call.
const HTTP_SEND: &str = "http::client::send";
/// How often the releaser checks whether every held request has arrived.
const ARRIVAL_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// The pause between two releases, so that the completions land in the oplog in release order.
const RELEASE_PACING: Duration = Duration::from_millis(50);
/// How long the first parallel invocation may take, held responses included.
const FIRST_INVOCATION_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the invocation that repairs an incomplete body write may take.
const REPAIR_INVOCATION_TIMEOUT: Duration = Duration::from_secs(60);
/// The host function that writes a chunk of an outgoing request body.
const CONTENTS_WRITE: &str = "http::types::request::contents-write";
/// How long a raw server connection waits for more request bytes before it answers.
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(30);

type ReleaseChannels = Arc<Mutex<HashMap<u16, oneshot::Sender<()>>>>;

/// A `/post-example` server that records every request body and holds the responses of the
/// first [`CONCURRENT_SENDS`] requests until the test releases them by their `X-Test` id.
///
/// Each held handler registers a release channel keyed by the guest-assigned `X-Test` request
/// id (0..16), so the release order is tied to request identity rather than network arrival
/// order. Later requests (the post-restart invocation) respond immediately, as does everything
/// once `holding` is cleared (the releaser gave up), so a straggler cannot block forever after
/// a release timeout.
struct HeldResponses {
    server: LocalHttpServer,
    held: ReleaseChannels,
    arrivals: Arc<AtomicUsize>,
    holding: Arc<AtomicBool>,
    captured_body: Arc<Mutex<Vec<String>>>,
}

impl HeldResponses {
    async fn serve() -> anyhow::Result<Self> {
        let held: ReleaseChannels = Arc::new(Mutex::new(HashMap::new()));
        let arrivals = Arc::new(AtomicUsize::new(0));
        let holding = Arc::new(AtomicBool::new(true));
        let captured_body: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let held_in_server = held.clone();
        let arrivals_in_server = arrivals.clone();
        let holding_in_server = holding.clone();
        let captured_body_in_server = captured_body.clone();
        let route = Router::new().route(
            "/post-example",
            post(move |headers: HeaderMap, body: Bytes| {
                let held = held_in_server.clone();
                let arrivals = arrivals_in_server.clone();
                let holding = holding_in_server.clone();
                let captured_body = captured_body_in_server.clone();
                async move {
                    let header = headers
                        .get("X-Test")
                        .map(|h| h.to_str().unwrap().to_string())
                        .unwrap_or("no X-Test header".to_string());
                    let body = String::from_utf8(body.to_vec()).unwrap();
                    {
                        let mut capture = captured_body.lock().unwrap();
                        capture.push(body.clone());
                    }
                    if arrivals.fetch_add(1, Ordering::SeqCst) < CONCURRENT_SENDS as usize
                        && holding.load(Ordering::SeqCst)
                    {
                        let id: u16 = header
                            .parse()
                            .expect("the first invocation's requests carry numeric X-Test ids");
                        let (release_tx, release_rx) = oneshot::channel();
                        let previous = held.lock().unwrap().insert(id, release_tx);
                        assert!(
                            previous.is_none(),
                            "request id {id} must arrive exactly once while responses are held"
                        );
                        let _ = release_rx.await;
                    }
                    format!(
                        "{{ \"percentage\" : 0.25, \"message\": \"response message {header}\" }}"
                    )
                }
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self {
            server,
            held,
            arrivals,
            holding,
            captured_body,
        })
    }

    fn captured_count(&self) -> usize {
        self.captured_body.lock().unwrap().len()
    }

    /// Releases the held responses once all [`CONCURRENT_SENDS`] requests are in flight, in
    /// reverse request-id order, [`RELEASE_PACING`] apart, so the completions land in the oplog
    /// out of initiation order. When they do not all arrive in time, it first stops the holding
    /// and drops every held channel so the blocked handlers answer and the invocation cannot
    /// hang the test.
    fn spawn_reverse_releaser(&self) -> JoinHandle<()> {
        let held = self.held.clone();
        let arrivals = self.arrivals.clone();
        let holding = self.holding.clone();
        spawn(
            async move {
                let all_arrived = poll_until(
                    SETTLE_TIMEOUT,
                    ARRIVAL_POLL_INTERVAL,
                    "every held request to arrive",
                    || {
                        let held = &held;
                        async move {
                            let held = held.lock().unwrap();
                            Ok(if (0..CONCURRENT_SENDS).all(|id| held.contains_key(&id)) {
                                Ok(())
                            } else {
                                Err(format!("{} held", held.len()))
                            })
                        }
                    },
                )
                .await;
                if all_arrived.is_err() {
                    holding.store(false, Ordering::SeqCst);
                    held.lock().unwrap().clear();
                    panic!(
                        "all 16 concurrent requests (distinct X-Test ids 0..16) must arrive while \
                         every response is held; {} arrived",
                        arrivals.load(Ordering::SeqCst)
                    );
                }
                for id in (0..CONCURRENT_SENDS).rev() {
                    let release_tx = held
                        .lock()
                        .unwrap()
                        .remove(&id)
                        .expect("a held release channel exists for every request id");
                    let _ = release_tx.send(());
                    tokio::time::sleep(RELEASE_PACING).await;
                }
            }
            .in_current_span(),
        )
    }
}

/// The durable record proves both the overlap and the out-of-order completion the server
/// enforced: all 16 send `Start` entries precede every send `End` entry, and the `End` order is
/// not the `Start` order.
fn assert_sends_overlap_and_complete_out_of_order(oplog: &[PublicOplogEntryWithIndex]) {
    let ended: Vec<OplogIndex> = oplog
        .starts_of(HTTP_SEND)
        .into_iter()
        .map(|start| start.oplog_index)
        .filter(|start| !oplog.call(*start).ends.is_empty())
        .collect();
    assert_eq!(
        ended.len(),
        CONCURRENT_SENDS as usize,
        "all 16 concurrent sends must complete with an End"
    );
    let send_starts: HashSet<_> = ended.iter().copied().collect();
    let max_start_index = *ended.iter().max().unwrap();
    let mut ends_in_oplog_order: Vec<(OplogIndex, OplogIndex)> = send_starts
        .iter()
        .flat_map(|start| {
            oplog
                .call(*start)
                .ends
                .into_iter()
                .map(move |end| (end.oplog_index, *start))
        })
        .collect();
    ends_in_oplog_order.sort_by_key(|(idx, _)| *idx);
    let min_end_entry_index = ends_in_oplog_order
        .iter()
        .map(|(idx, _)| *idx)
        .min()
        .unwrap();
    assert!(
        min_end_entry_index > max_start_index,
        "all 16 sends must overlap: every send Start (last at {max_start_index}) must \
         precede every send End (first at {min_end_entry_index})"
    );
    let ends_by_start: Vec<_> = ends_in_oplog_order
        .iter()
        .map(|(_, start_index)| *start_index)
        .collect();
    assert!(
        !ends_by_start.is_sorted(),
        "the reverse-order releases must complete the sends out of initiation order, but \
         the End entries follow the Start order exactly: {ends_by_start:?}"
    );
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn go_parallel_http_from_goroutines_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let responses = HeldResponses::serve().await?;
    let response_releaser = responses.spawn_reverse_releaser();
    let http = go_agent(&test, "HttpAgent", "go-parallel-1", responses.server.env()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let first = within(
        FIRST_INVOCATION_TIMEOUT,
        "the first parallel invocation to complete once the held responses are released",
        executor.invoke_and_await_typed::<Vec<String>>(
            &component,
            &http.key,
            "run-parallel",
            data_value!(CONCURRENT_SENDS),
        ),
    )
    .await??;
    assert_eq!(first.len(), CONCURRENT_SENDS as usize);
    assert_eq!(responses.captured_count(), CONCURRENT_SENDS as usize);
    response_releaser.await?;

    assert_sends_overlap_and_complete_out_of_order(
        &executor.get_oplog(&http.id, OplogIndex::INITIAL).await?,
    );

    executor.check_oplog_is_queryable(&http.id).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    // The fresh invocation first forces a full replay of the previous
    // invocation's interleaved concurrent-send records, then runs live.
    let second = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &http.key,
            "run-parallel",
            data_value!(CONCURRENT_SENDS),
        )
        .await?;
    assert_eq!(second.len(), CONCURRENT_SENDS as usize);
    assert_eq!(
        responses.captured_count(),
        2 * CONCURRENT_SENDS as usize,
        "the replayed sends must be served from the oplog, not re-issued: only the fresh \
         invocation's requests reach the server"
    );

    executor.check_oplog_is_queryable(&http.id).await?;

    drop(executor);
    drop(responses);

    Ok(())
}

/// The `/post-example` route of [`go_http_write_acknowledgement_repairs_an_incomplete_start`]. It
/// records each request body and answers `repaired response`.
struct UploadServer {
    server: LocalHttpServer,
    uploads: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl UploadServer {
    async fn serve() -> anyhow::Result<Self> {
        let uploads = Arc::new(Mutex::new(Vec::new()));
        let captured = uploads.clone();
        let route = Router::new().route(
            "/post-example",
            post(move |body: Bytes| {
                captured.lock().unwrap().push(body.to_vec());
                async { "repaired response" }
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self { server, uploads })
    }

    fn uploads(&self) -> Vec<Vec<u8>> {
        self.uploads.lock().unwrap().clone()
    }
}

/// A crash after the native consumer accepted a request-body write and its `Start` recorded the
/// outcome, but before its `End`, leaves the `Start` incomplete. The keyed invocation after the
/// crash repairs it with one `End` and one delivery.
#[test]
#[timeout("5m")]
async fn go_http_write_acknowledgement_repairs_an_incomplete_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let server = UploadServer::serve().await?;
    let http = go_agent(
        &test,
        "HttpAgent",
        "incomplete-write-ack",
        server.server.env(),
    )
    .await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    // Hold the End of the first accepted body write.
    let (accepted, release) = executor.gate_next_oplog_function_end(
        &http.id.agent_id,
        HostFunctionName::P3HttpRequestContentsWrite,
        true,
    );
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &http.key,
            &key,
            "run-parallel",
            data_value!(1u16),
        )
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the accepted body write to reach its End",
        accepted,
    )
    .await??;
    executor.commit_oplog(&http.id.agent_id).await?;
    let before = executor.get_oplog(&http.id, OplogIndex::INITIAL).await?;

    // The crash window: the write's Start records the completed outcome and has no End.
    let write = *before
        .starts_of(CONTENTS_WRITE)
        .first()
        .expect("native acceptance must append its outcome before End");
    let PublicOplogEntry::Start(write_start) = &write.entry else {
        unreachable!("starts_of selects Start entries")
    };
    let request = HostRequestP3HttpRequestBodyWrite::from_value(
        write_start
            .request
            .as_ref()
            .expect("the write Start records its request")
            .value(),
    )?;
    assert_eq!(request.sequence, 0);
    assert_eq!(request.offered, 6);
    assert_eq!(
        request.outcome,
        SerializableP3HttpWriteOutcome::Completed(6)
    );
    assert!(before.call(write.oplog_index).ends.is_empty());

    // Crash the agent at the held End, then run the keyed invocation again.
    let crashed = executor.signal_simulated_crash(&http.id.agent_id).await?;
    release.send(()).unwrap();
    within(SETTLE_TIMEOUT, "the simulated crash", crashed).await??;
    let result = within(
        REPAIR_INVOCATION_TIMEOUT,
        "the keyed invocation to repair the incomplete write",
        executor.invoke_and_await_typed_with_key::<Vec<String>>(
            &component,
            &http.key,
            &key,
            "run-parallel",
            data_value!(1u16),
        ),
    )
    .await??;
    let after = executor.get_oplog(&http.id, OplogIndex::INITIAL).await?;

    // The invocation completes, and the incomplete Start gets one End and a delivery.
    assert_eq!(result, vec!["repaired response"]);
    let repaired = after.call(write.oplog_index);
    assert_eq!(repaired.ends.len(), 1);
    assert!(!repaired.deliveries.is_empty());

    // Every upload carries the one body of the goroutine.
    let uploads = server.uploads();
    assert!(!uploads.is_empty());
    assert!(uploads.iter().all(|body| body == b"body 0"));
    Ok(())
}

/// Serves one raw HTTP/1.1 exchange per connection. `respond` gets everything the client sent
/// before it closed its side or sent a complete chunked body, and returns the bytes to write
/// back (or nothing, to close without answering).
async fn raw_http_server(
    respond: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
) -> anyhow::Result<RawHttpServer> {
    let respond = Arc::new(respond);
    let (errors, _) = unbounded_channel::<anyhow::Result<()>>();
    RawHttpServer::serve(errors, move |socket| {
        let respond = respond.clone();
        exchange(socket, move |received| respond(received))
    })
    .await
}

async fn exchange(mut socket: TcpStream, respond: impl Fn(&[u8]) -> Vec<u8>) -> anyhow::Result<()> {
    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let headers_end = received.windows(4).position(|w| w == b"\r\n\r\n");
        let complete = match headers_end {
            Some(end) => {
                let head = String::from_utf8_lossy(&received[..end]).to_lowercase();
                !head.contains("transfer-encoding: chunked")
                    || received[end + 4..].ends_with(b"0\r\n\r\n")
            }
            None => false,
        };
        if complete {
            break;
        }
        match within(
            CONNECTION_READ_TIMEOUT,
            "more request bytes",
            socket.read(&mut buf),
        )
        .await
        {
            Ok(Ok(n)) if n > 0 => received.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    let answer = respond(&received);
    if !answer.is_empty() {
        let _ = socket.write_all(&answer).await;
    }
    let _ = socket.shutdown().await;
    Ok(())
}

/// A response that ends before its announced `Content-Length` makes reading the
/// body fail. The transport reports the error of the trailers future instead of
/// a clean EOF after the bytes that arrived.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_http_truncated_response_body_is_an_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;

    let server = raw_http_server(|_| {
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhello".to_vec()
    })
    .await?;

    let http = go_agent(&test, "HttpAgent", "go-http-truncated-1", server.env()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let result = executor
        .invoke_and_await_typed::<String>(&component, &http.key, "read-truncated", data_value!())
        .await?;

    drop(executor);
    drop(server);

    assert!(result.starts_with("body error: "), "{result}");
    Ok(())
}

/// A request body whose reader fails midway fails the request. The transport
/// resolves the request's trailers future with an error, so the host does not
/// finish the chunked body and the server never sees a complete upload.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_http_failing_request_body_fails_the_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;

    let complete_uploads = Arc::new(AtomicUsize::new(0));
    let complete_uploads_in_server = complete_uploads.clone();
    let server = raw_http_server(move |received| {
        if received.ends_with(b"0\r\n\r\n") {
            complete_uploads_in_server.fetch_add(1, Ordering::SeqCst);
            b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\ncomplete".to_vec()
        } else {
            Vec::new()
        }
    })
    .await?;

    let http = go_agent(&test, "HttpAgent", "go-http-failing-body-1", server.env()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let result = executor
        .invoke_and_await_typed::<String>(&component, &http.key, "post-failing-body", data_value!())
        .await?;

    drop(executor);
    drop(server);

    assert!(result.starts_with("request error: "), "{result}");
    assert_eq!(complete_uploads.load(Ordering::SeqCst), 0);
    Ok(())
}

/// The host function that observes a request's transmission future.
const BODY_TRANSMISSION: &str = "http::types::request::body-transmission";

/// The Go transport never reads a request's transmission future: it drops it once `send` has
/// taken the request, and drops the request headers itself when one of them is rejected.
/// Dropping an unread transmission future must record nothing, so a successful request, a
/// failed `send` and a rejected header leave no `body-transmission` call in the oplog, and a
/// restart replays all three without divergence or a repeated request. The `send` fails because
/// the server reads the complete upload and closes the connection without a response.
///
/// The oplog is what this test can observe. That the component's handle tables are empty at
/// idle was shown with a resource survey of the Wasmtime handle tables, which no test can read.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_http_unread_transmission_records_nothing_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;

    let gets = Arc::new(AtomicUsize::new(0));
    let posts = Arc::new(AtomicUsize::new(0));
    let (gets_in_server, posts_in_server) = (gets.clone(), posts.clone());
    // The server counts an upload before it closes the connection without a response, so the
    // upload arrives before the `send` fails.
    let (post_received, mut post_receipts) = unbounded_channel::<()>();
    let server = raw_http_server(move |received| {
        if received.starts_with(b"GET ") {
            gets_in_server.fetch_add(1, Ordering::SeqCst);
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec()
        } else {
            if received.starts_with(b"POST ") {
                posts_in_server.fetch_add(1, Ordering::SeqCst);
                let _ = post_received.send(());
            }
            Vec::new()
        }
    })
    .await?;

    let http = go_agent(
        &test,
        "HttpAgent",
        "go-http-unread-transmission-1",
        server.env(),
    )
    .await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let succeeded = executor
        .invoke_and_await_typed::<String>(&component, &http.key, "callback", data_value!("a"))
        .await?;
    let send_failed = executor
        .invoke_and_await_typed::<String>(&component, &http.key, "post-unanswered", data_value!())
        .await?;
    let header_rejected = executor
        .invoke_and_await_typed::<String>(&component, &http.key, "invalid-header", data_value!())
        .await?;
    let live = settled_oplog(&executor, &http.id, 4).await?;
    within(
        SETTLE_TIMEOUT,
        "the server to receive the unanswered upload",
        post_receipts.recv(),
    )
    .await?
    .expect("the server dropped its upload signal before an upload arrived");
    let live_posts = posts.load(Ordering::SeqCst);

    let executor = executor.restart(Teardown::Drop).await?;

    // A fresh invocation replays the three calls above before it runs live.
    let after_replay = executor
        .invoke_and_await_typed::<String>(&component, &http.key, "callback", data_value!("b"))
        .await?;
    let replayed = settled_oplog(&executor, &http.id, 5).await?;
    executor.check_oplog_is_queryable(&http.id).await?;

    drop(executor);
    drop(server);

    // The three outcomes the transport reports.
    assert_eq!(succeeded, "ok");
    assert!(send_failed.starts_with("request error: "), "{send_failed}");
    assert!(
        header_rejected.starts_with("request error: ")
            && header_rejected.contains("golem/http: invalid header \"bad header\""),
        "{header_rejected}"
    );

    // Replay serves the recorded success and the recorded send failure and sends neither again:
    // only the two live GETs arrive, and no upload attempt follows the restart.
    assert_eq!(after_replay, "ok");
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    assert_eq!(posts.load(Ordering::SeqCst), live_posts);

    // Both histories are settled: every call has its terminal, and `settled_oplog` waited for the
    // settlement of every invocation.
    OplogShape::of(&live).assert_settled();
    OplogShape::of(&replayed).assert_settled();

    // No unread transmission future opened a durable call, live or after the replay.
    assert!(
        live.starts_of(BODY_TRANSMISSION).is_empty(),
        "{}",
        live.describe()
    );
    assert!(
        replayed.starts_of(BODY_TRANSMISSION).is_empty(),
        "{}",
        replayed.describe()
    );
    Ok(())
}

/// The oplog of `agent` once it has `finished` finished invocations, its initialization included,
/// and a settlement of each.
/// An invocation returns at its `AgentInvocationFinished`, before its `AgentInvocationSettled`.
async fn settled_oplog(
    executor: &(impl TestDsl + Sync),
    agent: &OwnedAgentId,
    finished: usize,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    executor
        .wait_for_oplog(
            agent,
            SETTLE_TIMEOUT,
            format!("{finished} finished invocations and a settlement of each"),
            |oplog| {
                let settled: HashSet<_> = oplog
                    .iter()
                    .filter_map(|entry| match &entry.entry {
                        PublicOplogEntry::AgentInvocationSettled(params) => {
                            Some(params.invocation_id)
                        }
                        _ => None,
                    })
                    .collect();
                let finished_ids: Vec<_> = oplog
                    .iter()
                    .filter_map(|entry| match &entry.entry {
                        PublicOplogEntry::AgentInvocationFinished(params) => {
                            Some(params.invocation_id)
                        }
                        _ => None,
                    })
                    .collect();
                finished_ids.len() == finished && finished_ids.iter().all(|id| settled.contains(id))
            },
        )
        .await
}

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

use crate::Tracing;
use axum::Router;
use axum::routing::{get, post, put};
use bytes::Bytes;
use futures::StreamExt;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::payload::types::{
    SerializableP3HttpBodyChunk, SerializableP3HttpWriteOutcome,
};
use golem_common::model::oplog::{
    HostRequest, HostRequestP3HttpRequestBodyWrite, HostResponse,
    HostResponseP3HttpClientConsumeBodyChunk, OplogEntry, OplogIndex, PublicAgentInvocation,
    PublicOplogEntry, PublicOplogEntryWithIndex, PublicSpanOutcome,
};
use golem_common::model::{AgentStatus, IdempotencyKey, OwnedAgentId};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{
    AgentResult, CALL_TIMEOUT, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, within,
};
use golem_test_framework::local_http::{LocalHttpServer, RawHttpServer, read_request_headers};
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::golem_config::{
    HttpClientConfig, HttpClientEnabledConfig, OplogConfig,
};
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, ConsumeBodyChunkEndGateHandle, ConsumeBodyReplyDeferHandle, LastUniqueId,
    PrecompiledComponent, ReplayAdmissionStage as Stage, RequestPayloadOutage, Teardown,
    TestContext, TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    assert_worker_error, start, start_with_http_client_config, start_with_oplog_config,
    start_with_overrides,
};
use http::HeaderMap;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::spawn;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tracing::Instrument;

mod concurrent_recovery;
mod sse_source_recovery;
mod transition_probe;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

/// How long the raw servers wait for the client to close a connection.
const PEER_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a test waits for an event that its raw server reports.
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for an invocation that does not wait on a held server response.
const SHORT_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for an invocation that first replays the recorded history.
const RECOVERY_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a test waits for an invocation of 16 parallel sends whose responses it holds.
const PARALLEL_CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a test waits for an interrupted worker to report `Interrupted`.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(10);
/// The host function that writes a chunk of an outgoing request body.
const CONTENTS_WRITE: &str = "http::types::request::contents-write";
/// The host function that writes the trailers of an outgoing request body.
const TRAILERS_WRITE: &str = "http::types::request::trailers-write";
/// The body that `HttpClient4` writes to its retained request.
const DEFERRED_BODY: &[u8] = b"deferred";

/// An agent of the `http_tests` component, started with the environment of a local server.
struct HttpClient {
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

/// Stores `http_tests` and starts the agent `agent_type` with `env`.
async fn start_http_client(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    http_tests: &PrecompiledComponent,
    agent_type: &str,
    env: HashMap<String, String>,
) -> anyhow::Result<HttpClient> {
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!(agent_type);
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    Ok(HttpClient {
        component,
        agent_id,
        worker_id,
    })
}

/// The `/post-example` route of the reqwest tests. It answers with the `X-Test` header in the
/// message and records each request body.
struct ExampleServer {
    server: LocalHttpServer,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl ExampleServer {
    async fn start() -> anyhow::Result<Self> {
        let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_in_server = bodies.clone();
        let route = Router::new().route(
            "/post-example",
            post(move |headers: HeaderMap, body: Bytes| async move {
                let header = headers
                    .get("X-Test")
                    .map(|h| h.to_str().unwrap().to_string())
                    .unwrap_or("no X-Test header".to_string());
                let body = String::from_utf8(body.to_vec()).unwrap();
                {
                    let mut capture = bodies_in_server.lock().unwrap();
                    capture.push(body.clone());
                }
                format!("{{ \"percentage\" : 0.25, \"message\": \"response message {header}\" }}")
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self { server, bodies })
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }

    fn last_body(&self) -> String {
        self.bodies
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the server must have received a request body")
    }
}

/// A `GET /` route that answers `response` and counts its requests.
struct CountingGetServer {
    server: LocalHttpServer,
    requests: Arc<AtomicUsize>,
}

impl CountingGetServer {
    async fn start(response: &'static str) -> anyhow::Result<Self> {
        let requests = Arc::new(AtomicUsize::new(0));
        let route = {
            let requests = requests.clone();
            Router::new().route(
                "/",
                get(move || {
                    let requests = requests.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        response
                    }
                }),
            )
        };
        let server = LocalHttpServer::serve(route).await?;
        Ok(Self { server, requests })
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// A raw server whose `GET /stalled-body` response declares a 1 MiB body and sends none of it.
/// It reports each answered request head on `events`.
async fn serve_stalled_body(
    events: UnboundedSender<anyhow::Result<()>>,
) -> anyhow::Result<RawHttpServer> {
    RawHttpServer::serve(events.clone(), move |mut stream| {
        let events = events.clone();
        async move {
            let request = read_request_headers(&mut stream).await?;
            anyhow::ensure!(
                request.starts_with(b"GET /stalled-body "),
                "unexpected request: {}",
                String::from_utf8_lossy(&request)
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1048576\r\n\r\n")
                .await?;
            stream.flush().await?;
            let _ = events.send(Ok(()));
            futures::future::pending::<()>().await;
            #[allow(unreachable_code)]
            Ok(())
        }
    })
    .await
}

#[test]
#[tracing::instrument]
async fn http_client(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let route = Router::new().route(
        "/",
        post(move |headers: HeaderMap, body: Bytes| async move {
            let header = headers.get("X-Test").unwrap().to_str().unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            format!("response is {header} {body}")
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let mut env = http_server.env();
    env.insert("RUST_BACKTRACE".to_string(), "full".to_string());
    let client = start_http_client(&executor, &context, http_tests, "HttpClient", env).await?;
    let rx = executor.capture_output(&client.worker_id).await?;

    let result = executor
        .invoke_and_await_typed::<String>(&client.component, &client.agent_id, "run", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(rx);
    drop(http_server);

    assert_eq!(result, "200 response is test-header test-body");
    Ok(())
}

/// The routes that the retained request of `HttpClient4` reaches. `POST /deferred` records each
/// body. `GET /release-write` reports a release sender on `release_requests` and answers once the
/// test sends on it.
struct DeferredUploadServer {
    server: LocalHttpServer,
    uploads: Arc<Mutex<Vec<Vec<u8>>>>,
    release_requests: UnboundedReceiver<oneshot::Sender<()>>,
}

impl DeferredUploadServer {
    async fn start() -> anyhow::Result<Self> {
        let uploads = Arc::new(Mutex::new(Vec::new()));
        let captured = uploads.clone();
        let (release_sender, release_requests) = mpsc::unbounded_channel();
        let router = Router::new()
            .route(
                "/deferred",
                post(move |body: Bytes| {
                    captured.lock().unwrap().push(body.to_vec());
                    async { "accepted" }
                }),
            )
            .route(
                "/release-write",
                get(move || {
                    let (release, wait) = oneshot::channel();
                    release_sender.send(release).unwrap();
                    async move {
                        wait.await.unwrap();
                        "released"
                    }
                }),
            );
        let server = LocalHttpServer::serve(router).await?;
        Ok(Self {
            server,
            uploads,
            release_requests,
        })
    }

    fn uploads(&self) -> Vec<Vec<u8>> {
        self.uploads.lock().unwrap().clone()
    }
}

/// The request of a recorded request-body write `Start`.
fn body_write_request(
    start: &PublicOplogEntryWithIndex,
) -> anyhow::Result<HostRequestP3HttpRequestBodyWrite> {
    let PublicOplogEntry::Start(params) = &start.entry else {
        anyhow::bail!("expected a Start at {}", start.oplog_index);
    };
    let request = params
        .request
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("the Start at {} has no request", start.oplog_index))?;
    Ok(HostRequestP3HttpRequestBodyWrite::from_value(
        request.value(),
    )?)
}

/// The `End` entries of the calls that start at `starts`, in oplog order.
fn ends_of<'a>(
    oplog: &'a [PublicOplogEntryWithIndex],
    starts: &[&PublicOplogEntryWithIndex],
) -> Vec<&'a PublicOplogEntryWithIndex> {
    oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(end)
                if starts.iter().any(|start| start.oplog_index == end.start_index))
        })
        .collect()
}

/// An outgoing request body that the guest never sends returns to the guest as unsent, also
/// after a write to it and after a cancelled write, and records no body write. A restart then
/// finds no stored send error.
#[test]
#[test_r::timeout("2m")]
async fn outgoing_http_unsent_body_returns_to_the_guest_without_write_records(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        HashMap::new(),
    )
    .await?;

    for (write_first, cancel) in [(false, false), (true, false), (true, true)] {
        let result = within(
            CALL_TIMEOUT,
            format!("consume_unsent_request_body(write_first: {write_first}, cancel: {cancel})"),
            executor.invoke_and_await_typed::<String>(
                &client.component,
                &client.agent_id,
                "consume_unsent_request_body",
                data_value!(write_first, cancel),
            ),
        )
        .await??;
        assert_eq!(result, "unsent");
    }
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    let executor = executor.restart(Teardown::Drop).await?;
    let send_error = within(
        CALL_TIMEOUT,
        "stored_send_error after the restart",
        executor.invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "stored_send_error",
            data_value!(),
        ),
    )
    .await??;

    // An unsent body records no write.
    assert!(
        oplog.starts_of(CONTENTS_WRITE).is_empty(),
        "an unsent body must record no contents write: {}",
        oplog.describe()
    );
    assert!(
        oplog.starts_of(TRAILERS_WRITE).is_empty(),
        "an unsent body must record no trailers write: {}",
        oplog.describe()
    );

    // The recovered agent has no send error.
    assert_eq!(send_error, "none");
    Ok(())
}

/// A request whose body the guest wrote before a send writes the body only when a later
/// invocation sends the request. The write settles under that invocation, and a restart replays
/// it without uploading the body again.
#[test]
#[test_r::timeout("2m")]
async fn outgoing_http_retained_request_write_settles_and_replays_across_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let server = DeferredUploadServer::start().await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        server.server.env(),
    )
    .await?;

    // Retain an unsent request across invocations.
    let retained = within(
        CALL_TIMEOUT,
        "retain_unsent_request",
        executor.invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "retain_unsent_request",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(retained, "unsent");
    let send_error = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "stored_send_error",
            data_value!(),
        )
        .await?;
    assert_eq!(send_error, "none");
    let before = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    let settled_before_acceptance = before
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("the invocations must settle while the native consumer is absent");

    // Without a send nothing writes the body.
    assert!(before.starts_of(CONTENTS_WRITE).is_empty());
    assert!(server.uploads().is_empty());

    // A later invocation sends the retained request.
    let status = executor
        .invoke_and_await_typed::<u16>(
            &client.component,
            &client.agent_id,
            "send_retained_request",
            data_value!(),
        )
        .await?;
    assert_eq!(status, 200);
    let after = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    let writes = after.starts_of(CONTENTS_WRITE);
    let write_ends = ends_of(&after, &writes);

    // The first write offers the whole body, and every write comes after the earlier
    // invocations finished and ends.
    assert!(!writes.is_empty());
    let first_write = body_write_request(writes[0])?;
    assert_eq!(first_write.sequence, 0);
    assert_eq!(first_write.offered, 8);
    assert!(matches!(
        first_write.outcome,
        SerializableP3HttpWriteOutcome::Cancelled(0) | SerializableP3HttpWriteOutcome::Completed(8)
    ));
    assert!(
        writes
            .iter()
            .all(|entry| entry.oplog_index > settled_before_acceptance)
    );
    assert_eq!(write_ends.len(), writes.len());
    assert_eq!(server.uploads(), vec![DEFERRED_BODY.to_vec()]);

    // A restart replays the writes before a fresh invocation, without another upload.
    let executor = executor.restart(Teardown::Drop).await?;
    let send_error = within(
        CALL_TIMEOUT,
        "replay to finish the retained writer before a fresh invocation starts",
        executor.invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "stored_send_error",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(send_error, "none");
    let replayed = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(replayed.starts_of(CONTENTS_WRITE), writes);
    assert_eq!(ends_of(&replayed, &writes), write_ends);
    assert_eq!(server.uploads(), vec![DEFERRED_BODY.to_vec()]);
    Ok(())
}

/// Where `HttpClient4.send_intercepted_request` holds the write of its retained body.
#[derive(Clone, Copy, Debug)]
enum InterceptedWrite {
    /// The guest queues the write, sends an unrelated request and cancels the write after the
    /// native consumer took the body.
    QueuedCancel,
    /// The guest writes the trailers and then the body; the executor restarts before the
    /// contents write starts live.
    PendingAtRestart,
}

impl InterceptedWrite {
    /// The scenario argument of `send_intercepted_request`.
    fn scenario(self) -> u8 {
        match self {
            Self::QueuedCancel => 1,
            Self::PendingAtRestart => 2,
        }
    }
}

/// A retained request body whose write the guest cancels after the native consumer took it, or
/// whose write is pending at a restart, is uploaded once and its write is delivered once, also
/// after a restart.
#[test]
#[test_r::timeout("4m")]
async fn outgoing_http_queued_cancel_and_pending_contents_replay_without_duplicate_uploads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for write in [
        InterceptedWrite::QueuedCancel,
        InterceptedWrite::PendingAtRestart,
    ] {
        intercepted_write_replays_without_duplicate_uploads(
            last_unique_id,
            deps,
            http_tests,
            write,
        )
        .await?;
    }
    Ok(())
}

/// Sends the retained request with its body write held as `write` says, completes the keyed
/// invocation, and restarts. The send records one completed write and one delivery of it, and
/// the body is uploaded once.
async fn intercepted_write_replays_without_duplicate_uploads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    write: InterceptedWrite,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut server = DeferredUploadServer::start().await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        server.server.env(),
    )
    .await?;
    let retained = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "retain_unsent_request",
            data_value!(),
        )
        .await?;
    assert_eq!(retained, "unsent");

    // Start the send and hold its body write. The admission gate stays armed until the end of
    // the scenario: dropping it releases the held write.
    let mut acceptance = matches!(write, InterceptedWrite::PendingAtRestart).then(|| {
        executor.gate_next_replay_access_admission(
            &client.worker_id.agent_id,
            CONTENTS_WRITE,
            Stage::BeforeLiveStart,
        )
    });
    let ready = executor.signal_next_http_contents_write_ready(&client.worker_id.agent_id);
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &client.component,
            &client.agent_id,
            &key,
            "send_intercepted_request",
            data_value!(write.scenario()),
        )
        .await?;
    let executor = match write {
        InterceptedWrite::QueuedCancel => {
            let release = within(
                CALL_TIMEOUT,
                "the unrelated request",
                server.release_requests.recv(),
            )
            .await?
            .expect("the unrelated request must arrive");
            within(CALL_TIMEOUT, "the contents write to be ready", ready).await??;
            release.send(()).unwrap();
            executor
        }
        InterceptedWrite::PendingAtRestart => {
            let acceptance = acceptance
                .as_mut()
                .expect("the pending write arms the admission gate");
            within(
                CALL_TIMEOUT,
                "the contents write to reach its live start",
                acceptance.entered(),
            )
            .await?;
            executor.commit_oplog(&client.worker_id.agent_id).await?;
            let entries = executor
                .get_oplog(&client.worker_id, OplogIndex::INITIAL)
                .await?;
            assert!(
                !entries.starts_of(TRAILERS_WRITE).is_empty(),
                "the trailers write must be recorded before the restart"
            );
            assert!(
                entries.starts_of(CONTENTS_WRITE).is_empty(),
                "the held contents write must have no Start at the restart"
            );
            executor.restart(Teardown::Drop).await?
        }
    };

    // The keyed invocation completes the send with one accepted write and one upload.
    let status = within(
        SETTLE_TIMEOUT,
        "the intercepted send to complete",
        executor.invoke_and_await_typed_with_key::<u16>(
            &client.component,
            &client.agent_id,
            &key,
            "send_intercepted_request",
            data_value!(write.scenario()),
        ),
    )
    .await??;
    assert_eq!(status, 200);
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    let writes = oplog.starts_of(CONTENTS_WRITE);
    assert_eq!(writes.len(), 1);
    let write_start = writes[0].oplog_index;
    let accepted = body_write_request(writes[0])?;
    assert_eq!(accepted.sequence, 0);
    assert_eq!(accepted.offered, 8);
    assert_eq!(
        accepted.outcome,
        SerializableP3HttpWriteOutcome::Completed(8)
    );
    assert_eq!(server.uploads(), vec![DEFERRED_BODY.to_vec()]);

    // A restart replays the send without changing the stored history.
    executor.commit_oplog(&client.worker_id.agent_id).await?;
    let stored_before = executor.stored_oplog(&client.worker_id.agent_id).await;
    let executor = executor.restart(Teardown::Drop).await?;
    let send_error = within(
        SETTLE_TIMEOUT,
        "stored_send_error after the restart",
        executor.invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "stored_send_error",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(send_error, "none");
    let stored_after = executor.stored_oplog(&client.worker_id.agent_id).await;
    assert_eq!(
        &stored_after[..stored_before.len()],
        stored_before.as_slice()
    );

    // The write is delivered once, the body is uploaded once and the unrelated request is not
    // sent again.
    for entries in [&stored_before, &stored_after] {
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry,
                    OplogEntry::CompletionDelivered { start_index, .. }
                        if *start_index == write_start))
                .count(),
            1
        );
    }
    assert_eq!(server.uploads(), vec![DEFERRED_BODY.to_vec()]);
    assert!(server.release_requests.try_recv().is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
async fn http_client_using_reqwest(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = ExampleServer::start().await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient2",
        http_server.server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(&client.component, &client.agent_id, "run", data_value!())
        .await?;

    let captured_body = http_server.last_body();

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    assert_eq!(
        result,
        "200 ExampleResponse { percentage: 0.25, message: Some(\"response message Golem\") }"
    );
    assert_eq!(
        captured_body,
        "{\"name\":\"Something\",\"amount\":42,\"comments\":[\"Hello\",\"World\"]}".to_string()
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn http_client_using_reqwest_async(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = ExampleServer::start().await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient3",
        http_server.server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(&client.component, &client.agent_id, "run", data_value!())
        .await?;
    let captured_body = http_server.last_body();

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    assert_eq!(
        result,
        "200 ExampleResponse { percentage: 0.25, message: Some(\"response message Golem\") }"
    );
    assert_eq!(
        captured_body,
        "{\"name\":\"Something\",\"amount\":42,\"comments\":[\"Hello\",\"World\"]}".to_string()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn http_client_using_reqwest_async_parallel(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let http_server = ExampleServer::start().await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient3",
        http_server.server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "run_parallel",
            data_value!(32u16),
        )
        .await?;
    let mut captured_body = http_server.bodies();
    captured_body.sort();

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    let return_value = result.into_return_value().expect("Expected a return value");
    let SchemaValue::List { elements: lst } = &return_value else {
        panic!("Expected List, got {:?}", return_value)
    };
    assert_eq!(lst.len(), 32);
    assert_eq!(
        captured_body,
        vec![
            r#"{"name":"Something","amount":0,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":1,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":10,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":11,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":12,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":13,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":14,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":15,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":16,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":17,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":18,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":19,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":2,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":20,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":21,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":22,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":23,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":24,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":25,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":26,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":27,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":28,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":29,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":3,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":30,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":31,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":4,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":5,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":6,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":7,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":8,"comments":["Hello","World"]}"#.to_string(),
            r#"{"name":"Something","amount":9,"comments":["Hello","World"]}"#.to_string(),
        ]
    );

    Ok(())
}

/// The `/post-example` route of [`http_client_using_reqwest_async_parallel_replay`]. The first
/// 16 requests (the first invocation) are held: each handler registers a release channel keyed
/// by the guest-assigned `X-Test` request id (0..16) and answers only when the test releases it,
/// so the release order is tied to request identity rather than network arrival order. Later
/// requests (the post-restart invocation) respond immediately, as does everything once
/// `holding` is cleared (the releaser gave up), so a straggler cannot block forever after a
/// release timeout.
struct HeldResponsesServer {
    server: LocalHttpServer,
    bodies: Arc<Mutex<Vec<String>>>,
    held: Arc<Mutex<HashMap<u16, oneshot::Sender<()>>>>,
    holding: Arc<AtomicBool>,
}

impl HeldResponsesServer {
    async fn start() -> anyhow::Result<Self> {
        let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_in_server = bodies.clone();
        let held: Arc<Mutex<HashMap<u16, oneshot::Sender<()>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let held_in_server = held.clone();
        let arrivals = Arc::new(AtomicUsize::new(0));
        let arrivals_in_server = arrivals.clone();
        let holding = Arc::new(AtomicBool::new(true));
        let holding_in_server = holding.clone();

        let route = Router::new().route(
            "/post-example",
            post(move |headers: HeaderMap, body: Bytes| {
                let held = held_in_server.clone();
                let arrivals = arrivals_in_server.clone();
                let holding = holding_in_server.clone();
                let captured_body = bodies_in_server.clone();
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
                    if arrivals.fetch_add(1, Ordering::SeqCst) < 16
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
            bodies,
            held,
            holding,
        })
    }

    /// Releases the held responses once all 16 concurrent requests (ids 0..16) are in flight,
    /// in reverse request-id order, pacing the releases so the completions land in the oplog
    /// out of initiation order. On timeout it first stops the holding and drops every held
    /// channel so the blocked handlers answer and the invocation cannot hang the test.
    fn release_in_reverse_order_once_all_arrived(&self) -> JoinHandle<()> {
        let held_in_releaser = self.held.clone();
        let holding_in_releaser = self.holding.clone();
        spawn(
            async move {
                let all_arrived = within(SETTLE_TIMEOUT, "all 16 requests to arrive", async {
                    loop {
                        if (0..16u16).all(|id| held_in_releaser.lock().unwrap().contains_key(&id)) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                if all_arrived.is_err() {
                    holding_in_releaser.store(false, Ordering::SeqCst);
                    held_in_releaser.lock().unwrap().clear();
                    panic!(
                        "all 16 concurrent requests (distinct X-Test ids 0..16) must arrive while \
                         every response is held"
                    );
                }
                for id in (0..16u16).rev() {
                    let release_tx = held_in_releaser
                        .lock()
                        .unwrap()
                        .remove(&id)
                        .expect("a held release channel exists for every request id");
                    let _ = release_tx.send(());
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            .in_current_span(),
        )
    }

    fn body_count(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }
}

/// Regression test: concurrent HTTP sends interleave their durable
/// records in the oplog in network/scheduling order, so an executor restart
/// must replay them claim-based rather than positionally. The server holds
/// every response of the first invocation until all 16 requests have arrived
/// (forcing all 16 sends to overlap), then releases the responses in reverse
/// request-id order (forcing completions out of initiation order). The durable
/// record must show the overlap (every send `Start` precedes every send `End`)
/// and the inversion (`End` order differs from `Start` order). A restart then
/// forces a full oplog replay of the interleaved records before a fresh
/// invocation runs live.
#[test]
#[tracing::instrument]
async fn http_client_using_reqwest_async_parallel_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = HeldResponsesServer::start().await?;
    let response_releaser = http_server.release_in_reverse_order_once_all_arrived();
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient3",
        http_server.server.env(),
    )
    .await?;

    run_overlapping_sends_completing_out_of_order(
        &executor,
        &client,
        &http_server,
        response_releaser,
    )
    .await?;
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    replay_overlapping_sends_then_run_live(&executor, &client, &http_server).await?;
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

/// Runs the first invocation of 16 parallel sends while the server holds and then releases the
/// responses in reverse order, and checks its durable record.
async fn run_overlapping_sends_completing_out_of_order(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    http_server: &HeldResponsesServer,
    response_releaser: JoinHandle<()>,
) -> anyhow::Result<()> {
    let result = within(
        PARALLEL_CALL_TIMEOUT,
        "the first parallel invocation to complete once the held responses are released",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "run_parallel",
            data_value!(16u16),
        ),
    )
    .await??;
    let return_value = result.into_return_value().expect("Expected a return value");
    let SchemaValue::List { elements: lst } = &return_value else {
        panic!("Expected List, got {return_value:?}")
    };
    assert_eq!(lst.len(), 16);
    assert_eq!(http_server.body_count(), 16);
    response_releaser.await?;

    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_sends_overlap_and_complete_out_of_order(&oplog);
    Ok(())
}

/// The durable record must prove both the overlap and the out-of-order completion the server
/// enforced: all 16 send `Start` entries precede every send `End` entry, and the `End` order is
/// not the `Start` order.
fn assert_sends_overlap_and_complete_out_of_order(oplog: &[PublicOplogEntryWithIndex]) {
    OplogRules::of(oplog)
        .ended_calls("http::client::send", 16)
        .check();
    let sends = partition_starts(oplog, "http::client::send");
    let send_starts: HashSet<_> = sends.ended.iter().copied().collect();
    let max_start_index = *sends.ended.iter().max().unwrap();
    let ends_in_oplog_order: Vec<_> = oplog
        .iter()
        .filter_map(|e| match &e.entry {
            PublicOplogEntry::End(p) if send_starts.contains(&p.start_index) => {
                Some((e.oplog_index, p.start_index))
            }
            _ => None,
        })
        .collect();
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

/// The fresh invocation first forces a full replay of the previous invocation's interleaved
/// concurrent-send records, then runs live.
async fn replay_overlapping_sends_then_run_live(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    http_server: &HeldResponsesServer,
) -> anyhow::Result<()> {
    let result2 = executor
        .invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "run_parallel",
            data_value!(16u16),
        )
        .await?;
    let return_value2 = result2
        .into_return_value()
        .expect("Expected a return value");
    let SchemaValue::List { elements: lst2 } = &return_value2 else {
        panic!("Expected List, got {return_value2:?}")
    };
    assert_eq!(lst2.len(), 16);
    assert_eq!(
        http_server.body_count(),
        32,
        "the replayed sends must be served from the oplog, not re-issued: only the fresh \
         invocation's 16 requests reach the server"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn outgoing_http_contains_trace_context_headers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let traceparents = Arc::new(Mutex::new(Vec::new()));
    let traceparents_clone = traceparents.clone();

    let route = Router::new().route(
        "/post-example",
        post(move |headers: HeaderMap| async move {
            traceparents_clone.lock().unwrap().push(
                headers
                    .get("traceparent")
                    .map(|h| h.to_str().unwrap().to_string()),
            );
            json!({
                "percentage": 0.0,
                "message": null
            })
            .to_string()
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient2",
        http_server.env(),
    )
    .await?;

    executor
        .invoke_and_await_agent(&client.component, &client.agent_id, "run", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    // Restart the executor to force a full oplog replay, then run a fresh invocation: the replay
    // must not re-send the recorded request, and the new live request must again carry a
    // trace-context header.
    let executor = executor.restart(Teardown::Drop).await?;

    executor
        .invoke_and_await_agent(&client.component, &client.agent_id, "run", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    // Exactly the two live requests reached the server, each with a W3C trace-context header.
    let traceparents = traceparents.lock().unwrap();
    assert_eq!(traceparents.len(), 2);
    for traceparent in traceparents.iter() {
        let traceparent = traceparent
            .as_ref()
            .expect("the outgoing p3 HTTP request must carry a traceparent header");
        // W3C trace context: version-traceid-spanid-flags
        let parts: Vec<&str> = traceparent.split('-').collect();
        assert_eq!(
            parts.len(),
            4,
            "traceparent header is not in W3C format: {traceparent}"
        );
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2].len(), 16);
    }

    Ok(())
}

/// A response created by a P3 `client::send` and dropped without consuming its
/// body finishes its `outgoing-http-request` span through a deferred drop
/// event; the owning operation's embedded span finish must replay symmetrically. The
/// restart + re-invocation would fail with an unexpected-oplog-entry error if
/// the replay-side drain did not consume the recorded entry at the same point.
#[test]
#[tracing::instrument]
async fn outgoing_http_response_dropped_without_consuming_body_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let route = Router::new().route("/", get(|| async { "hello" }));
    let http_server = LocalHttpServer::serve(route).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_and_drop_response",
            data_value!(),
        )
        .await?;
    assert_eq!(result, "200");

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    // Restart and invoke again: the first invocation (send + unconsumed drop +
    // deferred span finish) replays fully before the second runs live.
    let executor = executor.restart(Teardown::Drop).await?;

    let result2 = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_and_drop_response",
            data_value!(),
        )
        .await?;
    assert_eq!(result2, "200");

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

async fn wait_for_peer_close(stream: &mut TcpStream) -> anyhow::Result<bool> {
    let mut byte = [0u8; 1];
    let closed = within(
        PEER_CLOSE_TIMEOUT,
        "the peer to close the connection",
        stream.read(&mut byte),
    )
    .await??
        == 0;
    Ok(closed)
}

/// Like [`wait_for_peer_close`], but tolerates the peer still writing data
/// (e.g. a streamed request body) before aborting: reads and discards bytes
/// until the peer closes the connection or the deadline expires.
async fn wait_for_peer_close_draining_data(stream: &mut TcpStream) -> anyhow::Result<bool> {
    let mut buffer = [0u8; 4096];
    let closed = within(
        PEER_CLOSE_TIMEOUT,
        "the peer to close the connection",
        async {
            loop {
                if stream.read(&mut buffer).await? == 0 {
                    break Ok::<bool, std::io::Error>(true);
                }
            }
        },
    )
    .await??;
    Ok(closed)
}

async fn recv_close_event(
    rx: &mut UnboundedReceiver<anyhow::Result<bool>>,
) -> anyhow::Result<bool> {
    within(EVENT_TIMEOUT, "a close event of the raw server", rx.recv())
        .await?
        .transpose()
        .map(|closed| closed.unwrap_or(false))
}

/// Partitions every durable `Start` entry with the given public function name
/// by its terminal in the oplog: terminated by `Cancelled`, terminated by
/// `End`, or left without a terminal (`incomplete` — the durable shape of an
/// idempotent call dropped mid-flight, re-executed live on replay).
#[derive(Debug)]
struct PartitionedStarts {
    cancelled: Vec<OplogIndex>,
    ended: Vec<OplogIndex>,
    incomplete: Vec<OplogIndex>,
}

impl PartitionedStarts {
    fn counts(&self) -> TerminalCounts {
        TerminalCounts {
            cancelled: self.cancelled.len(),
            ended: self.ended.len(),
            incomplete: self.incomplete.len(),
        }
    }
}

/// How many `Start` entries of one function end in `Cancelled`, end in `End`, or have no
/// terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TerminalCounts {
    cancelled: usize,
    ended: usize,
    incomplete: usize,
}

impl TerminalCounts {
    const fn new(cancelled: usize, ended: usize, incomplete: usize) -> Self {
        Self {
            cancelled,
            ended,
            incomplete,
        }
    }
}

/// Rules on the `Start` entries of one host function, by how their calls end.
trait CallOutcomes {
    /// `count` `Start` entries of `function`, each with one `End` and no `Cancelled`.
    fn ended_calls(self, function: &str, count: usize) -> Self;
    /// `count` `Start` entries of `function`, each with one `Cancelled` and no `End`.
    fn cancelled_calls(self, function: &str, count: usize) -> Self;
    /// `count` `Start` entries of `function`, none with an `End` or a `Cancelled`.
    fn open_calls(self, function: &str, count: usize) -> Self;
    /// No `Start` entry of `function`.
    fn no_calls(self, function: &str) -> Self;
}

impl CallOutcomes for OplogRules<'_> {
    fn ended_calls(self, function: &str, count: usize) -> Self {
        starts_of_function(self, function, count)
            .calls(Calls::named(function))
            .each_has(Terminals::exactly(1).ends_only().no_cancelled())
    }

    fn cancelled_calls(self, function: &str, count: usize) -> Self {
        starts_of_function(self, function, count)
            .calls(Calls::named(function))
            .each_has(Terminals::exactly(1))
            .calls(Calls::named(function))
            .each_has(Terminals::none().ends_only())
    }

    fn open_calls(self, function: &str, count: usize) -> Self {
        starts_of_function(self, function, count)
            .calls(Calls::named(function))
            .each_has(Terminals::none())
    }

    fn no_calls(self, function: &str) -> Self {
        starts_of_function(self, function, 0)
    }
}

fn starts_of_function<'a>(rules: OplogRules<'a>, function: &str, count: usize) -> OplogRules<'a> {
    let name = function.to_string();
    rules.count(
        format!("{function} Start"),
        Count::exactly(count),
        move |entry| matches!(entry, PublicOplogEntry::Start(start) if start.function_name == name),
    )
}

/// Every `Start` of the response-body recorder, which the host spawns for the guest's
/// consume-body call, is numbered under the closest `AgentInvocationStarted` before it: the
/// invocation that was running when the recorder recorded it.
fn assert_body_recorders_numbered_under_their_invocations(oplog: &[PublicOplogEntryWithIndex]) {
    let mut invocation = None;
    let mut recorded = 0;
    for entry in oplog {
        match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(_) => invocation = Some(entry.oplog_index),
            PublicOplogEntry::Start(params)
                if params
                    .function_name
                    .starts_with("http::types::response::consume-body") =>
            {
                recorded += 1;
                assert_eq!(
                    params.invocation_id.map(|id| id.anchor),
                    invocation,
                    "the recorder Start at {} must be numbered under the invocation running before it",
                    entry.oplog_index
                );
            }
            _ => {}
        }
    }
    assert!(recorded > 0, "the body recorder must record Starts");
}

fn partition_starts(oplog: &[PublicOplogEntryWithIndex], function_name: &str) -> PartitionedStarts {
    let mut partitioned = PartitionedStarts {
        cancelled: Vec::new(),
        ended: Vec::new(),
        incomplete: Vec::new(),
    };
    for entry in oplog {
        let PublicOplogEntry::Start(params) = &entry.entry else {
            continue;
        };
        if params.function_name != function_name {
            continue;
        }
        let start_index = entry.oplog_index;
        let terminals: Vec<bool> = oplog
            .iter()
            .filter_map(|e| match &e.entry {
                PublicOplogEntry::End(p) if p.start_index == start_index => Some(true),
                PublicOplogEntry::Cancelled(p) if p.start_index == start_index => Some(false),
                _ => None,
            })
            .collect();
        match terminals.as_slice() {
            [] => partitioned.incomplete.push(start_index),
            [true] => partitioned.ended.push(start_index),
            [false] => partitioned.cancelled.push(start_index),
            multiple => panic!(
                "the durable Start at {start_index} has multiple terminals ({multiple:?}); \
                 every Start must have at most one End or Cancelled"
            ),
        }
    }
    partitioned
}

fn assert_cancelled_send_spans(oplog: &[PublicOplogEntryWithIndex], outcome: PublicSpanOutcome) {
    for entry in oplog {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            continue;
        };
        if start.function_name != "http::client::send" {
            continue;
        }
        let opening = start.span_started.as_ref().expect("send span opening");
        let closes = oplog
            .iter()
            .filter_map(|entry| {
                let finished = match &entry.entry {
                    PublicOplogEntry::End(end) => end.span_finished.as_ref(),
                    PublicOplogEntry::Cancelled(cancelled) => cancelled.span_finished.as_ref(),
                    _ => None,
                }?;
                (finished.span_id == opening.span_id).then_some((entry.oplog_index, finished))
            })
            .collect::<Vec<_>>();
        assert_eq!(closes.len(), 1, "each send must close its span once");
        assert_eq!(closes[0].1.outcome, outcome);
        assert!(closes[0].1.finished_at >= opening.started_at);
        let invocation_end = oplog
            .iter()
            .find(|candidate| {
                candidate.oplog_index > entry.oplog_index
                    && matches!(
                        candidate.entry,
                        PublicOplogEntry::AgentInvocationFinished(_)
                    )
            })
            .expect("completed invocation");
        assert!(closes[0].0 < invocation_end.oplog_index);
    }
}

/// Asserts the durable record of `expected_reads` guest-cancelled pending body
/// reads (each a full `get_and_cancel_pending_body_read` run): the send and the
/// `consume-body` parent complete with `End`, and each pending chunk read is
/// terminated by an `End` persisting the `Cancelled` chunk marker — no orphaned
/// `Start` anywhere.
fn assert_cancelled_body_read_entries(oplog: &[PublicOplogEntryWithIndex], expected_reads: usize) {
    OplogRules::of(oplog)
        .ended_calls("http::client::send", expected_reads)
        .ended_calls("http::types::response::consume-body", expected_reads)
        .ended_calls("http::types::response::consume-body-chunk", expected_reads)
        .check();
    let chunks = partition_starts(oplog, "http::types::response::consume-body-chunk");
    let chunk_ended = chunks.ended;

    let expected_marker: HostResponse = HostResponseP3HttpClientConsumeBodyChunk {
        chunk: SerializableP3HttpBodyChunk::Cancelled,
    }
    .into();
    let expected_marker = expected_marker
        .into_typed_schema_value()
        .expect("rendering the expected Cancelled chunk marker failed");
    for start_index in chunk_ended {
        let response = oplog
            .iter()
            .find_map(|e| match &e.entry {
                PublicOplogEntry::End(p) if p.start_index == start_index => p.response.clone(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing End response for the chunk read at {start_index}"));
        assert_eq!(
            response, expected_marker,
            "the guest-cancelled chunk read at {start_index} must persist the Cancelled chunk \
             marker as its recorded terminal"
        );
    }
}

async fn recv_request_event(rx: &mut UnboundedReceiver<anyhow::Result<()>>) -> anyhow::Result<()> {
    within(
        EVENT_TIMEOUT,
        "a request event of the raw server",
        rx.recv(),
    )
    .await?
    .transpose()?
    .unwrap_or(());
    Ok(())
}

fn assert_partial_body_drop_result(result: &str) {
    let len = result
        .strip_prefix("200 first-chunk=")
        .and_then(|len| len.parse::<usize>().ok())
        .expect("partial body drop result must report a 200 status and first chunk length");
    assert!(len > 0, "partial body drop must read a non-empty chunk");
}

#[test]
#[tracing::instrument]
async fn outgoing_http_pending_body_read_can_be_cancelled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let http_server = serve_stalled_body(request_tx).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;

    let result = within(
        SHORT_CALL_TIMEOUT,
        "the cancelled pending body read",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_and_cancel_pending_body_read",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;

    assert_eq!(result, "cancelled-during-body-read(200)");
    recv_request_event(&mut request_rx).await?;
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn outgoing_http_pending_body_read_cancellation_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let http_server = serve_stalled_body(request_tx).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;

    let result = within(
        SHORT_CALL_TIMEOUT,
        "the cancelled pending body read",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_and_cancel_pending_body_read",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(result, "cancelled-during-body-read(200)");
    recv_request_event(&mut request_rx).await?;

    // The cancelled pending chunk read must be terminated durably: an `End`
    // persisting the `Cancelled` chunk marker, with the send and consume-body
    // parent completed normally and no orphaned `Start`.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_cancelled_body_read_entries(&oplog, 1);

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let result2 = within(
        SETTLE_TIMEOUT,
        "the replayed and the live cancelled pending body read",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_and_cancel_pending_body_read",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(result2, "cancelled-during-body-read(200)");
    recv_request_event(&mut request_rx).await?;

    // The first cancelled read replayed positionally and the second ran live:
    // both must be recorded with the same shape.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_cancelled_body_read_entries(&oplog, 2);
    assert_body_recorders_numbered_under_their_invocations(&oplog);

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

/// The durable shape of one `get_and_cancel_body_read_after_signal` run in the
/// oplog: the guest's chunk demand was persisted as a completed child
/// `Start`/`End(Data)` pair, but the guest dropped the body reader before the
/// persisted bytes were delivered, so the child carries a `CompletionDiscarded`
/// marker placed after its `End` and settled before the `consume-body` parent's
/// terminal — which itself closes before the invocation's
/// `AgentInvocationFinished`.
struct DiscardedChunkEntries {
    chunk_start_index: OplogIndex,
    finished_index: OplogIndex,
}

/// Asserts the durable record of `expected_runs` gated-and-discarded body
/// chunk reads (each a full `get_and_cancel_body_read_after_signal` run) and
/// returns the entries of each run in oplog order. Every persisted chunk child
/// must be a completed `End` recording the exact gated `Data` bytes plus a
/// `CompletionDiscarded` marker referencing it — never a delivered read, a
/// `Cancelled` terminal, or an orphaned `Start` — and each run's marker must
/// settle before its `consume-body` parent terminal, which must land before
/// the run's `AgentInvocationSettled`.
fn assert_discarded_body_chunk_entries(
    oplog: &[PublicOplogEntryWithIndex],
    expected_runs: usize,
    expected_chunk_bytes: &[u8],
) -> Vec<DiscardedChunkEntries> {
    // Each run performs three sends: /gated-body, /cancel-signal and
    // /cancel-done, all completing normally.
    OplogRules::of(oplog)
        .ended_calls("http::client::send", expected_runs * 3)
        .ended_calls("http::types::response::consume-body", expected_runs)
        .ended_calls("http::types::response::consume-body-chunk", expected_runs)
        .check();
    let chunks = partition_starts(oplog, "http::types::response::consume-body-chunk");

    let expected_chunk: HostResponse = HostResponseP3HttpClientConsumeBodyChunk {
        chunk: SerializableP3HttpBodyChunk::Data(expected_chunk_bytes.to_vec()),
    }
    .into();
    let expected_chunk = expected_chunk
        .into_typed_schema_value()
        .expect("rendering the expected Data chunk failed");

    let mut runs = Vec::new();
    for chunk_start_index in chunks.ended {
        let chunk_end = oplog
            .iter()
            .find_map(|e| match &e.entry {
                PublicOplogEntry::End(p) if p.start_index == chunk_start_index => {
                    Some((e.oplog_index, p.response.clone()))
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("missing End for the gated chunk read at {chunk_start_index}")
            });
        let (chunk_end_index, chunk_response) = chunk_end;
        assert_eq!(
            chunk_response,
            Some(expected_chunk.clone()),
            "the gated chunk read at {chunk_start_index} must persist the server's Data bytes \
             as its recorded terminal even though they were never delivered"
        );

        let markers: Vec<_> = oplog
            .iter()
            .filter_map(|e| match &e.entry {
                PublicOplogEntry::CompletionDiscarded(p) if p.start_index == chunk_start_index => {
                    Some(e.oplog_index)
                }
                _ => None,
            })
            .collect();
        let [marker_index] = markers.as_slice() else {
            panic!(
                "the discarded chunk read at {chunk_start_index} must have exactly one \
                 CompletionDiscarded marker, found {markers:?}"
            )
        };
        let marker_index = *marker_index;
        assert!(
            marker_index > chunk_end_index,
            "the CompletionDiscarded marker at {marker_index} must lie after the chunk End at \
             {chunk_end_index}"
        );

        // The enclosing parent is the nearest consume-body Start preceding the
        // chunk Start (each run opens its own parent).
        let parent_end_index = oplog
            .iter()
            .rev()
            .find_map(|e| match &e.entry {
                PublicOplogEntry::Start(p)
                    if p.function_name == "http::types::response::consume-body"
                        && e.oplog_index < chunk_start_index =>
                {
                    oplog.iter().find_map(|end| match &end.entry {
                        PublicOplogEntry::End(ep) if ep.start_index == e.oplog_index => {
                            Some(end.oplog_index)
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing completed consume-body parent for the chunk read at \
                     {chunk_start_index}"
                )
            });
        assert!(
            parent_end_index > marker_index,
            "the consume-body parent End at {parent_end_index} must settle after the child's \
             CompletionDiscarded marker at {marker_index}"
        );

        let finished_index = oplog
            .iter()
            .find_map(|e| {
                (e.oplog_index > chunk_start_index
                    && matches!(e.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .then_some(e.oplog_index)
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing AgentInvocationFinished after the chunk read at {chunk_start_index}"
                )
            });
        let settled_index = oplog
            .iter()
            .find_map(|e| {
                (e.oplog_index > finished_index
                    && matches!(e.entry, PublicOplogEntry::AgentInvocationSettled(_)))
                .then_some(e.oplog_index)
            })
            .unwrap_or_else(|| {
                panic!("missing AgentInvocationSettled after the chunk read at {chunk_start_index}")
            });
        assert!(
            parent_end_index < settled_index,
            "the consume-body parent End at {parent_end_index} must land before the \
             invocation's AgentInvocationSettled at {settled_index}"
        );

        runs.push(DiscardedChunkEntries {
            chunk_start_index,
            finished_index,
        });
    }
    runs.sort_by_key(|run| run.chunk_start_index);
    runs
}

/// One live `get_and_cancel_body_read_after_signal` round against the gated
/// test server: waits for the server to send the gated body chunk, waits for
/// the armed oplog gate to report the chunk's `End(Data)` durable (producer
/// paused before guest delivery), releases the withheld `/cancel-signal`
/// response so the guest's race drops the pending read and the body, waits for
/// the guest's `/cancel-done` confirmation that the reply path is gone, and
/// only then releases the paused producer — whose delivery must now fail and
/// record the child's `CompletionDiscarded` marker.
async fn drive_gated_body_discard_round(
    gate: &mut ConsumeBodyChunkEndGateHandle,
    gated_rx: &mut UnboundedReceiver<anyhow::Result<()>>,
    done_rx: &mut UnboundedReceiver<anyhow::Result<()>>,
    cancel_signal_release: &Semaphore,
) -> anyhow::Result<()> {
    assert_eq!(
        cancel_signal_release.available_permits(),
        0,
        "each round must withhold cancellation until its own chunk is persisted"
    );
    recv_request_event(gated_rx).await?;
    within(
        GATE_TIMEOUT,
        "the gated chunk End to be appended",
        gate.appended(),
    )
    .await?;
    cancel_signal_release.add_permits(1);
    recv_request_event(done_rx).await?;
    gate.release();
    Ok(())
}

/// After a primary worker replays a completed invocation to its natural tail, the first scoped
/// host call of the next invocation must open its scope in live mode.
#[test]
#[tracing::instrument]
async fn outgoing_http_opens_scope_after_primary_replay_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const RESPONSE: &str = "replay-tail-body";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = CountingGetServer::start(RESPONSE).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.server.env(),
    )
    .await?;

    let first = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_idempotent",
            data_value!(),
        )
        .await?;
    assert_eq!(first, format!("200 {RESPONSE}"));

    executor.simulated_crash(&client.worker_id).await?;

    let second = within(
        RECOVERY_CALL_TIMEOUT,
        "the invocation after the replay tail",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_idempotent",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(second, format!("200 {RESPONSE}"));
    assert_eq!(
        http_server.requests(),
        2,
        "replay must not reissue the completed call and the new live call must run once"
    );
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);
    Ok(())
}

/// A restart after the send completed but before its spawned consume-body task committed the scope
/// `Start` must safely re-issue an idempotent request and continue the recorded invocation.
#[test]
#[tracing::instrument]
async fn outgoing_http_recovers_missing_consume_body_scope_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const RESPONSE: &str = "recovered-body";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let http_server = CountingGetServer::start(RESPONSE).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.server.env(),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_consume_body_scope_start(&client.worker_id.agent_id)
        .await;

    // Run until the consume-body scope `Start` is about to be committed.
    executor
        .invoke_agent_with_key(
            &client.component,
            &client.agent_id,
            &key,
            "get_idempotent",
            data_value!(),
        )
        .await?;
    within(
        CALL_TIMEOUT,
        "the consume-body scope Start gate",
        gate.reached(),
    )
    .await?;
    assert_eq!(http_server.requests(), 1);

    // Crash window: the send completed, the scope Start is not durable.
    let before_restart = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&before_restart)
        .ended_calls("http::client::send", 1)
        .no_calls("http::types::response::consume-body")
        .check();

    gate.abort_append();
    drop(gate);
    let executor = executor.restart(Teardown::Drop).await?;
    let result = within(
        RECOVERY_CALL_TIMEOUT,
        "the recovered invocation",
        executor.invoke_and_await_agent_with_key(
            &client.component,
            &client.agent_id,
            &key,
            "get_idempotent",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;

    // Recovery re-issues the body request once and records one send and one scope.
    assert_eq!(result, format!("200 {RESPONSE}"));
    assert_eq!(
        http_server.requests(),
        2,
        "recovery must perform exactly one body re-issue"
    );
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .ended_calls("http::client::send", 1)
        .ended_calls("http::types::response::consume-body", 1)
        .check();
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);
    Ok(())
}

/// A raw server for [`outgoing_http_recovers_incomplete_consume_body_scope_after_restart`]: it
/// answers `GET /` with a 13-byte body. For the first request it reports the first flushed
/// chunk on `first_chunk_rx` and sends the rest of the body only after `rest_release` gets a
/// permit.
struct TrickledBodyServer {
    server: RawHttpServer,
    requests: Arc<AtomicUsize>,
    first_chunk_rx: UnboundedReceiver<anyhow::Result<()>>,
    rest_release: Arc<Semaphore>,
}

impl TrickledBodyServer {
    const BODY_FIRST: &'static [u8] = b"streamed";
    const BODY_REST: &'static [u8] = b"-body";
    const RESPONSE: &'static str = "streamed-body";

    async fn start() -> anyhow::Result<Self> {
        let requests = Arc::new(AtomicUsize::new(0));
        let (first_chunk_tx, first_chunk_rx) = mpsc::unbounded_channel();
        let rest_release = Arc::new(Semaphore::new(0));

        let server = RawHttpServer::serve(first_chunk_tx.clone(), {
            let request_count = requests.clone();
            let rest_release = rest_release.clone();
            move |mut stream| {
                let request_count = request_count.clone();
                let rest_release = rest_release.clone();
                let first_chunk_tx = first_chunk_tx.clone();
                async move {
                    let request = read_request_headers(&mut stream).await?;
                    anyhow::ensure!(
                        request.starts_with(b"GET / "),
                        "unexpected request: {}",
                        String::from_utf8_lossy(&request)
                    );
                    let count = request_count.fetch_add(1, Ordering::SeqCst) + 1;
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 13\r\n\r\n")
                        .await?;
                    if count == 1 {
                        // Trickle the body in two flushes so at least one chunk's
                        // durable record forces the scope `Start` to become durable
                        // before the gated scope `End`. (The two flushes do not
                        // guarantee two distinct recorded chunks; the parent-scope
                        // shape asserted below does not depend on chunk count.)
                        stream.write_all(Self::BODY_FIRST).await?;
                        stream.flush().await?;
                        let _ = first_chunk_tx.send(Ok(()));
                        let _permit = rest_release.acquire().await?;
                        stream.write_all(Self::BODY_REST).await?;
                    } else {
                        stream.write_all(Self::BODY_FIRST).await?;
                        stream.write_all(Self::BODY_REST).await?;
                    }
                    stream.flush().await?;
                    Ok(())
                }
            }
        })
        .await?;

        Ok(Self {
            server,
            requests,
            first_chunk_rx,
            rest_release,
        })
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// A restart after every body chunk and the EOF committed, but before the consume-body scope
/// `End` did, must complete the retained scope under its recorded `Start` without re-issuing the
/// request or rolling back any history.
#[test]
#[tracing::instrument]
async fn outgoing_http_recovers_incomplete_consume_body_scope_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = TrickledBodyServer::start().await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.server.env(),
    )
    .await?;
    let key = IdempotencyKey::fresh();

    run_until_consume_body_scope_end(&executor, &client, &mut http_server, &key).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    recover_incomplete_consume_body_scope(&executor, &client, &http_server, &key).await?;

    // A fresh invocation forces Store reconstruction; looking up the completed key alone could
    // return its persisted result without replaying the repaired history.
    let executor = executor.restart(Teardown::Drop).await?;
    let next_key = IdempotencyKey::fresh();
    let replayed = within(
        RECOVERY_CALL_TIMEOUT,
        "the fresh invocation after reconstruction",
        executor.invoke_and_await_agent_with_key(
            &client.component,
            &client.agent_id,
            &next_key,
            "get_idempotent",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(replayed, format!("200 {}", TrickledBodyServer::RESPONSE));
    assert_eq!(
        http_server.requests(),
        2,
        "only the new invocation may issue another HTTP request after reconstruction"
    );

    drop(executor);
    drop(http_server);
    Ok(())
}

/// Runs the keyed invocation until every body chunk and the EOF are committed and the
/// consume-body scope `End` is held at its gate, checks that crash window, and drops the gated
/// `End`.
async fn run_until_consume_body_scope_end(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    http_server: &mut TrickledBodyServer,
    key: &IdempotencyKey,
) -> anyhow::Result<()> {
    let mut gate = executor
        .gate_next_consume_body_scope_end(&client.worker_id.agent_id)
        .await;

    executor
        .invoke_agent_with_key(
            &client.component,
            &client.agent_id,
            key,
            "get_idempotent",
            data_value!(),
        )
        .await?;
    recv_request_event(&mut http_server.first_chunk_rx).await?;
    http_server.rest_release.add_permits(1);
    within(
        CALL_TIMEOUT,
        "the consume-body scope End gate",
        gate.reached(),
    )
    .await?;
    assert_eq!(http_server.requests(), 1);

    let before_restart = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&before_restart)
        .ended_calls("http::client::send", 1)
        .open_calls("http::types::response::consume-body", 1)
        .check();

    gate.abort_append();
    drop(gate);
    Ok(())
}

/// Completes the keyed invocation after the restart and checks that the retained scope
/// continued under its recorded `Start`.
async fn recover_incomplete_consume_body_scope(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    http_server: &TrickledBodyServer,
    key: &IdempotencyKey,
) -> anyhow::Result<()> {
    let result = within(
        RECOVERY_CALL_TIMEOUT,
        "the recovered invocation",
        executor.invoke_and_await_agent_with_key(
            &client.component,
            &client.agent_id,
            key,
            "get_idempotent",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;

    assert_eq!(result, format!("200 {}", TrickledBodyServer::RESPONSE));
    assert_eq!(
        http_server.requests(),
        1,
        "recovery replays the recorded body and EOF and must not re-issue the request"
    );
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .ended_calls("http::client::send", 1)
        .ended_calls("http::types::response::consume-body", 1)
        .check();
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Revert(_))),
        0,
        "call-local consume-body recovery must not roll back any history"
    );
    executor.check_oplog_is_queryable(&client.worker_id).await?;
    Ok(())
}

/// Missing-scope recovery must refuse instead of deadlocking or resending when the guest keeps
/// its request body open until it can read the response body.
#[test]
#[tracing::instrument]
async fn outgoing_http_missing_consume_scope_refuses_full_duplex_body_cycle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    /// How long the test watches the retrying worker for a request re-issue.
    const REFUSAL_OBSERVATION_WINDOW: Duration = Duration::from_millis(500);

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let request_count = Arc::new(AtomicUsize::new(0));
    let route = {
        let request_count = request_count.clone();
        Router::new().route(
            "/early-response",
            put(move || {
                let request_count = request_count.clone();
                async move {
                    request_count.fetch_add(1, Ordering::SeqCst);
                    "early-body"
                }
            }),
        )
    };
    let http_server = LocalHttpServer::serve(route).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_consume_body_scope_start(&client.worker_id.agent_id)
        .await;

    executor
        .invoke_agent_with_key(
            &client.component,
            &client.agent_id,
            &key,
            "put_with_p3_body_open_until_response_read",
            data_value!(),
        )
        .await?;
    within(
        CALL_TIMEOUT,
        "the consume-body scope Start gate",
        gate.reached(),
    )
    .await?;
    assert_eq!(request_count.load(Ordering::SeqCst), 1);

    gate.abort_append();
    drop(gate);
    let executor = executor.restart(Teardown::Drop).await?;

    let invocation = executor.spawn_invoke_and_await_with_key(
        &client.component,
        &client.agent_id,
        &key,
        "put_with_p3_body_open_until_response_read",
        data_value!(),
    );
    executor
        .wait_for_status(&client.worker_id, AgentStatus::Retrying, CALL_TIMEOUT)
        .await?;
    tokio::time::sleep(REFUSAL_OBSERVATION_WINDOW).await;
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        1,
        "full-duplex recovery refusal must not re-issue the request"
    );
    invocation.abort();
    let _ = invocation.await;

    drop(executor);
    drop(http_server);
    Ok(())
}

/// A raw server for [`outgoing_http_persisted_body_chunk_discarded_before_delivery`].
/// `GET /gated-body` answers the headers and [`GatedDiscardServer::GATED_CHUNK`] of a 1 MiB body
/// and reports it on `gated_rx`; `GET /cancel-signal` answers only after
/// `cancel_signal_release` gets a permit; `GET /cancel-done` answers and reports it on
/// `done_rx`.
struct GatedDiscardServer {
    server: RawHttpServer,
    gated_rx: UnboundedReceiver<anyhow::Result<()>>,
    done_rx: UnboundedReceiver<anyhow::Result<()>>,
    cancel_signal_release: Arc<Semaphore>,
}

impl GatedDiscardServer {
    const GATED_CHUNK: &'static [u8] = b"gated-first-chunk";

    async fn start() -> anyhow::Result<Self> {
        let (gated_tx, gated_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let cancel_signal_release = Arc::new(Semaphore::new(0));

        let server = RawHttpServer::serve(gated_tx.clone(), {
            let cancel_signal_release = cancel_signal_release.clone();
            move |mut stream| {
                let gated_tx = gated_tx.clone();
                let done_tx = done_tx.clone();
                let cancel_signal_release = cancel_signal_release.clone();
                async move {
                    let request = read_request_headers(&mut stream).await?;
                    if request.starts_with(b"GET /gated-body ") {
                        // Headers plus one body data chunk; the rest of
                        // the declared body never arrives, so the next
                        // upstream read stalls while the persisted chunk
                        // sits at the gated delivery boundary.
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1048576\r\n\r\n")
                            .await?;
                        stream.write_all(Self::GATED_CHUNK).await?;
                        stream.flush().await?;
                        let _ = gated_tx.send(Ok(()));
                        futures::future::pending::<()>().await;
                    } else if request.starts_with(b"GET /cancel-signal ") {
                        // Withheld until the test wants the guest's race
                        // to drop the pending chunk read.
                        cancel_signal_release.acquire().await?.forget();
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                            .await?;
                        stream.flush().await?;
                    } else if request.starts_with(b"GET /cancel-done ") {
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                            .await?;
                        stream.flush().await?;
                        let _ = done_tx.send(Ok(()));
                    } else {
                        anyhow::bail!("unexpected request: {}", String::from_utf8_lossy(&request));
                    }
                    Ok(())
                }
            }
        })
        .await?;

        Ok(Self {
            server,
            gated_rx,
            done_rx,
            cancel_signal_release,
        })
    }
}

/// A response-body chunk whose durable `End(Data)` is already persisted when
/// the guest drops the body reader must not be delivered — live or on replay.
/// The test pauses the consume-body producer between the chunk's durable `End`
/// and its guest-facing delivery (via the test-utils oplog gate), makes the
/// deterministic guest drop the pending read and the body stream in that
/// window, and releases the producer only after the guest confirmed the drop:
/// the delivery fails, the child records a `CompletionDiscarded` marker, no
/// bytes reach the guest, and the parent still settles before
/// `AgentInvocationSettled`. After an executor restart the recorded run
/// replays (the replay-discarded chunk parks instead of being re-delivered)
/// and a second gated live run lands on top with the same durable shape.
#[test]
#[tracing::instrument]
async fn outgoing_http_persisted_body_chunk_discarded_before_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = GatedDiscardServer::start().await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.server.env(),
    )
    .await?;

    let result =
        discard_gated_body_chunk(&executor, &client, &mut http_server, SETTLE_TIMEOUT).await?;
    // The guest must observe the cancellation, never the gated bytes.
    assert_eq!(result, "cancelled-after-signal(200, 200) done=200");

    let oplog = settled_oplog(&executor, &client.worker_id).await?;
    assert_discarded_body_chunk_entries(&oplog, 1, GatedDiscardServer::GATED_CHUNK);
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    // Restart the executor: the second invocation first replays the recorded
    // run — where the replay-discarded chunk must park instead of being
    // re-delivered to the deterministic guest — and then runs a second gated
    // live round on top of it.
    let executor = executor.restart(Teardown::Drop).await?;
    let result2 =
        discard_gated_body_chunk(&executor, &client, &mut http_server, RECOVERY_CALL_TIMEOUT)
            .await?;
    assert_eq!(result2, "cancelled-after-signal(200, 200) done=200");

    // The replayed first run kept its durable shape (no re-delivery, no new
    // entries for it) and the second live run recorded the identical shape.
    let oplog = settled_oplog(&executor, &client.worker_id).await?;
    let runs = assert_discarded_body_chunk_entries(&oplog, 2, GatedDiscardServer::GATED_CHUNK);
    assert!(
        runs[0].finished_index < runs[1].chunk_start_index,
        "the two gated runs must be recorded in separate invocations \
         (first finished at {}, second chunk Start at {})",
        runs[0].finished_index,
        runs[1].chunk_start_index
    );
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

/// Arms the gate before the invocation that performs the gated read, then runs one
/// `get_and_cancel_body_read_after_signal` invocation within `call_timeout` together with
/// [`drive_gated_body_discard_round`], and returns the guest's result.
async fn discard_gated_body_chunk(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    http_server: &mut GatedDiscardServer,
    call_timeout: Duration,
) -> anyhow::Result<String> {
    let mut gate = executor
        .gate_first_consume_body_chunk_end(&client.worker_id.agent_id)
        .await;

    let invocation = within(
        call_timeout,
        "the gated body discard invocation",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_and_cancel_body_read_after_signal",
            data_value!(),
        ),
    );
    let (result, round) = tokio::join!(
        invocation,
        drive_gated_body_discard_round(
            &mut gate,
            &mut http_server.gated_rx,
            &mut http_server.done_rx,
            &http_server.cancel_signal_release,
        )
    );
    round?;
    result??.into_typed::<String>()
}

/// The oplog of `worker_id` once every invocation with a recorded result settled. An invocation
/// can settle after its caller got the result.
pub(crate) async fn settled_oplog(
    executor: &(impl TestDsl + Sync),
    worker_id: &OwnedAgentId,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    within(
        SETTLE_TIMEOUT,
        "every finished invocation to settle",
        async {
            loop {
                let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
                let finished =
                    oplog.count_of(|e| matches!(e, PublicOplogEntry::AgentInvocationFinished(_)));
                let settled =
                    oplog.count_of(|e| matches!(e, PublicOplogEntry::AgentInvocationSettled(_)));
                if finished == settled {
                    return Ok(oplog);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        },
    )
    .await?
}

fn completion_delivered_index(
    oplog: &[PublicOplogEntryWithIndex],
    start_index: OplogIndex,
) -> Option<OplogIndex> {
    oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::CompletionDelivered(params) if params.start_index == start_index => {
            Some(entry.oplog_index)
        }
        _ => None,
    })
}

fn assert_cancel_signal_precedes_body_delivery(oplog: &[PublicOplogEntryWithIndex]) {
    OplogRules::of(oplog)
        .ended_calls("http::client::send", 2)
        .ended_calls("http::types::response::consume-body-chunk", 1)
        .check();
    let sends = partition_starts(oplog, "http::client::send");
    let chunks = partition_starts(oplog, "http::types::response::consume-body-chunk");

    let signal_delivery = completion_delivered_index(oplog, sends.ended[1])
        .expect("the cancellation-signal send must be delivered");
    let chunk_delivery = completion_delivered_index(oplog, chunks.ended[0])
        .expect("the body chunk must be delivered");
    assert!(
        signal_delivery < chunk_delivery,
        "cancellation must start after signal delivery at {signal_delivery}, before body delivery \
         at {chunk_delivery}"
    );
}

async fn drive_gated_body_delivery_round(
    gate: &mut ConsumeBodyChunkEndGateHandle,
    reply_gate: &mut ConsumeBodyReplyDeferHandle,
    gated_rx: &mut UnboundedReceiver<anyhow::Result<()>>,
    cancel_signal_release: &Semaphore,
) -> anyhow::Result<()> {
    recv_request_event(gated_rx).await?;
    within(
        GATE_TIMEOUT,
        "the gated chunk End to be appended",
        gate.appended(),
    )
    .await?;
    gate.release();
    within(
        GATE_TIMEOUT,
        "the consume-body reply to be deferred",
        reply_gate.deferred(),
    )
    .await?;
    cancel_signal_release.add_permits(1);
    Ok(())
}

/// A replayed P3 body chunk that reaches a synchronously cancelled raw stream
/// read must still be copied into the guest's destination buffer. The test
/// queues a persisted live chunk without letting its pending read complete,
/// then releases a second HTTP response whose Rust guest continuation calls
/// `cancel-read`. The guest asserts both the transferred count and bytes. An
/// executor restart replays the same ordering before a side-effect-free method
/// runs, so the same guest assertions validate replay.
#[test]
#[tracing::instrument]
async fn outgoing_http_replayed_cancelled_body_read_preserves_delivered_bytes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const GATED_CHUNK: &[u8] = b"gated-first-chunk";
    const EXPECTED_RESULT: &str = "cancel-read(200, 200, 17)=gated-first-chunk";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let (gated_tx, mut gated_rx) = mpsc::unbounded_channel();
    let cancel_signal_release = Arc::new(Semaphore::new(0));

    let http_server = RawHttpServer::serve(gated_tx.clone(), {
        let cancel_signal_release = cancel_signal_release.clone();
        move |mut stream| {
            let gated_tx = gated_tx.clone();
            let cancel_signal_release = cancel_signal_release.clone();
            async move {
                let request = read_request_headers(&mut stream).await?;
                if request.starts_with(b"GET /gated-body ") {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1048576\r\n\r\n")
                        .await?;
                    stream.write_all(GATED_CHUNK).await?;
                    stream.flush().await?;
                    let _ = gated_tx.send(Ok(()));
                    futures::future::pending::<()>().await;
                } else if request.starts_with(b"GET /cancel-signal ") {
                    let _permit = cancel_signal_release.acquire().await?;
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                        .await?;
                    stream.flush().await?;
                } else {
                    anyhow::bail!("unexpected request: {}", String::from_utf8_lossy(&request));
                }
                Ok(())
            }
        }
    })
    .await?;

    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;
    let mut gate = executor
        .gate_first_consume_body_chunk_end(&client.worker_id.agent_id)
        .await;
    let mut reply_gate = executor
        .defer_first_consume_body_reply(&client.worker_id.agent_id)
        .await;

    let invocation = within(
        SETTLE_TIMEOUT,
        "the cancelled body read",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_and_cancel_body_read_with_bytes",
            data_value!(),
        ),
    );
    let (result, round) = tokio::join!(
        invocation,
        drive_gated_body_delivery_round(
            &mut gate,
            &mut reply_gate,
            &mut gated_rx,
            &cancel_signal_release,
        )
    );
    round?;
    assert_eq!(result??.into_typed::<String>()?, EXPECTED_RESULT);

    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_cancel_signal_precedes_body_delivery(&oplog);

    let executor = executor.restart(Teardown::Drop).await?;

    let result = within(
        RECOVERY_CALL_TIMEOUT,
        "the side-effect-free invocation after the replay",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "stored_send_error",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(result.into_typed::<String>()?, "none");

    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_cancel_signal_precedes_body_delivery(&oplog);
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);
    Ok(())
}

/// Dropping a pending GET aborts the request and records Cancelled. Reconstruction replays that
/// terminal without a resend; only the fresh invocation opens another connection.
#[test]
#[tracing::instrument]
async fn outgoing_http_response_future_cancel_aborts_request_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    check_cancelled_get(
        last_unique_id,
        deps,
        http_tests,
        "get_and_cancel_before_response",
        "cancelled-before-response",
    )
    .await
}

/// A guest that drops a send can still read the transmission future of its request. The read
/// gets the error of a dropped send, on the live path and in replay.
#[test]
#[tracing::instrument]
async fn outgoing_http_cancelled_send_resolves_a_pending_transmission_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    check_cancelled_get(
        last_unique_id,
        deps,
        http_tests,
        "get_and_cancel_with_pending_transmission",
        "Err(ErrorCode::InternalError(Some(\"Future indicating transmission result dropped without being resolved.\")))",
    )
    .await
}

/// Invokes `method`, which drops a pending GET, on a live agent and again after a restart, and
/// checks its result, the aborted connection and the recorded cancellation each time.
async fn check_cancelled_get(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    method: &str,
    expected: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let (closed_tx, mut closed_rx) = mpsc::unbounded_channel();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_in_server = accepted.clone();

    let http_server = spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepted_in_server.fetch_add(1, Ordering::SeqCst);
                let closed_tx = closed_tx.clone();
                spawn(async move {
                    let result = async {
                        let request = read_request_headers(&mut stream).await?;
                        if request.is_empty() {
                            // The peer aborted the connection before sending the
                            // request head (a send dropped mid-connect); already
                            // closed.
                            return Ok(true);
                        }
                        anyhow::ensure!(
                            request.starts_with(b"GET /delayed-response "),
                            "unexpected request: {}",
                            String::from_utf8_lossy(&request)
                        );
                        wait_for_peer_close(&mut stream).await
                    }
                    .await;
                    let _ = closed_tx.send(result);
                });
            }
        }
        .in_current_span(),
    );

    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        HashMap::from([("PORT".to_string(), host_http_port.to_string())]),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            method,
            data_value!(),
        )
        .await?;
    assert_eq!(result, expected);
    assert!(
        recv_close_event(&mut closed_rx).await?,
        "dropping the pending response future must close the in-flight request connection"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "the first invocation must issue exactly one live request"
    );

    // Guest cancellation is terminal even for GET. Reconstruction must not resend it.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .cancelled_calls("http::client::send", 1)
        .check();
    assert_cancelled_send_spans(&oplog, PublicSpanOutcome::Cancelled);

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let result2 = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            method,
            data_value!(),
        )
        .await?;
    assert_eq!(result2, expected);
    // Only the fresh invocation may open a connection after reconstruction.
    let post_restart_accepted = accepted.load(Ordering::SeqCst) - 1;
    assert_eq!(
        post_restart_accepted, 1,
        "replaying the cancelled GET must not re-issue the request"
    );
    for _ in 0..post_restart_accepted {
        assert!(
            recv_close_event(&mut closed_rx).await?,
            "every post-restart request connection must be aborted by the dropped send"
        );
    }

    // Replay retains the first terminal; the fresh send records its own cancellation.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .cancelled_calls("http::client::send", 2)
        .check();
    assert_cancelled_send_spans(&oplog, PublicSpanOutcome::Cancelled);

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

#[test]
#[tracing::instrument]
async fn outgoing_http_post_cancel_before_replay_start_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_server = connections.clone();
    let http_server = spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                connections_server.fetch_add(1, Ordering::SeqCst);
                spawn(async move {
                    let _ = read_request_headers(&mut stream).await;
                    let _ = wait_for_peer_close_draining_data(&mut stream).await;
                });
            }
        }
        .in_current_span(),
    );

    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        HashMap::from([("PORT".to_string(), host_http_port.to_string())]),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "post_and_cancel_before_response_then_checkpoint",
            data_value!(),
        )
        .await?;
    assert_eq!(result, "cancelled-before-response");
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    let executor = executor.restart(Teardown::Drop).await?;

    let mut send_admission = executor.gate_next_replay_access_admission(
        &client.worker_id.agent_id,
        "client::send",
        Stage::AfterScope,
    );
    let mut cancel_timer = executor.gate_next_replay_access_admission(
        &client.worker_id.agent_id,
        "monotonic-clock::wait-for",
        Stage::BeforeScope,
    );
    let invocation = executor.invoke_and_await_agent(
        &client.component,
        &client.agent_id,
        "post_and_cancel_before_response_then_checkpoint",
        data_value!(),
    );
    let coordinate = async {
        // The replayed timer can finish before the send reaches its admission gate.
        // Hold cancellation until both calls reach their gates. The send claim is owned by the
        // host and settles the invocation only after it claims the recorded `Start`, so send
        // admission opens once the guest has dropped the send: the guest makes its checkpoint
        // wait only after the drop.
        tokio::join!(send_admission.entered(), cancel_timer.entered());
        let mut checkpoint = executor.gate_next_replay_access_admission(
            &client.worker_id.agent_id,
            "monotonic-clock::wait-for",
            Stage::BeforeScope,
        );
        cancel_timer.release();
        checkpoint.entered().await;
        send_admission.release();
        checkpoint.release();
    };
    let (result2, ()) = within(SETTLE_TIMEOUT, "the replayed invocation", async {
        tokio::join!(invocation, coordinate)
    })
    .await?;
    assert_eq!(
        result2?.into_typed::<String>()?,
        "cancelled-before-response"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        2,
        "completed replay must not re-issue the POST"
    );

    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .no_calls("http::types::request::contents-write")
        .no_calls("http::types::request::trailers-write")
        .cancelled_calls("http::client::send", 2)
        .check();
    assert_cancelled_send_spans(&oplog, PublicSpanOutcome::Cancelled);

    drop(executor);
    http_server.abort();
    Ok(())
}

/// Dropping a still-pending P3 response future of a non-idempotent (POST)
/// send must record a durable `Start` + `Cancelled` pair (`Cancellable` drop
/// policy) and abort the underlying HTTP request. On replay after restart the
/// recorded `Cancelled` parks the send without touching the network — the
/// POST is never re-issued — and a second cancellation then runs live.
#[test]
#[tracing::instrument]
async fn outgoing_http_post_cancel_records_cancelled_and_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let (closed_tx, mut closed_rx) = mpsc::unbounded_channel();
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_server = connections.clone();

    let http_server = spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                connections_server.fetch_add(1, Ordering::SeqCst);
                let closed_tx = closed_tx.clone();
                spawn(async move {
                    let result = async {
                        let request = read_request_headers(&mut stream).await?;
                        anyhow::ensure!(
                            request.starts_with(b"POST /delayed-response "),
                            "unexpected request: {}",
                            String::from_utf8_lossy(&request)
                        );
                        // Never respond; drain any request-body bytes until
                        // the peer aborts the request.
                        wait_for_peer_close_draining_data(&mut stream).await
                    }
                    .await;
                    let _ = closed_tx.send(result);
                });
            }
        }
        .in_current_span(),
    );

    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        HashMap::from([("PORT".to_string(), host_http_port.to_string())]),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "post_and_cancel_before_response",
            data_value!(),
        )
        .await?;
    assert_eq!(result, "cancelled-before-response");
    assert!(
        recv_close_event(&mut closed_rx).await?,
        "dropping the pending response future must close the in-flight request connection"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    // A non-idempotent send uses the `Cancellable` drop policy: dropping the
    // pending response future records a `Cancelled` terminal for the
    // committed `Start`, so replay never re-issues the POST.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .cancelled_calls("http::client::send", 1)
        .check();
    assert_cancelled_send_spans(&oplog, PublicSpanOutcome::Cancelled);

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let result2 = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "post_and_cancel_before_response",
            data_value!(),
        )
        .await?;
    assert_eq!(result2, "cancelled-before-response");
    assert!(
        recv_close_event(&mut closed_rx).await?,
        "post-restart cancellation must still close the fresh live request connection"
    );

    // The replay of the first invocation resolved its send from the recorded
    // `Cancelled` entry without network I/O, so only the second live
    // invocation opened a new connection.
    assert_eq!(
        connections.load(Ordering::SeqCst),
        2,
        "replaying the cancelled POST send must not re-issue the request"
    );

    // Both the replayed and the fresh cancelled sends are recorded as
    // `Start` + `Cancelled` pairs.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .cancelled_calls("http::client::send", 2)
        .check();
    assert_cancelled_send_spans(&oplog, PublicSpanOutcome::Cancelled);
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0,
        "replaying a cancelled POST must not require a worker-level retry: {oplog:?}"
    );

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

/// The raw server of [`interrupt_while_parked_in_p3_http_response_wait`]. The first connection
/// never gets a response: it reports the request head on `request_rx` and the peer close on
/// `closed_rx`. Every later connection reports its request head on `replayed_rx` and gets
/// `200 hi`.
struct ParkedResponseServer {
    port: u16,
    task: JoinHandle<()>,
    request_rx: UnboundedReceiver<anyhow::Result<()>>,
    replayed_rx: UnboundedReceiver<()>,
    closed_rx: UnboundedReceiver<anyhow::Result<bool>>,
}

impl ParkedResponseServer {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let (replayed_tx, replayed_rx) = mpsc::unbounded_channel();
        let (closed_tx, closed_rx) = mpsc::unbounded_channel();

        let task = spawn(
            async move {
                let mut first = true;
                while let Ok((mut stream, _)) = listener.accept().await {
                    let is_first = first;
                    first = false;
                    let request_tx = request_tx.clone();
                    let replayed_tx = replayed_tx.clone();
                    let closed_tx = closed_tx.clone();
                    spawn(async move {
                        if is_first {
                            // Never respond; report when the peer aborts the request.
                            let result = async {
                                let _ = read_request_headers(&mut stream).await?;
                                let _ = request_tx.send(Ok(()));
                                wait_for_peer_close(&mut stream).await
                            }
                            .await;
                            let _ = closed_tx.send(result);
                        } else {
                            let _ = async {
                                let _ = read_request_headers(&mut stream).await?;
                                let _ = replayed_tx.send(());
                                stream
                                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi")
                                    .await?;
                                anyhow::Ok(())
                            }
                            .await;
                        }
                    });
                }
            }
            .in_current_span(),
        );

        Self {
            port,
            task,
            request_rx,
            replayed_rx,
            closed_rx,
        }
    }

    fn env(&self) -> HashMap<String, String> {
        HashMap::from([("PORT".to_string(), self.port.to_string())])
    }
}

/// The durable `Start` of the parked send and the `AgentInvocationStarted` of the invocation that
/// made it.
struct ParkedSend {
    send_start: OplogIndex,
    invocation_start: OplogIndex,
}

/// The `AgentInvocationStarted` entries after `after`.
fn invocation_starts_after(
    oplog: &[PublicOplogEntryWithIndex],
    after: OplogIndex,
) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter(|entry| entry.oplog_index > after)
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(_) => Some(entry.oplog_index),
            _ => None,
        })
        .collect()
}

/// The number of `AgentInvocationFinished` entries after `after`.
fn finished_count_after(oplog: &[PublicOplogEntryWithIndex], after: OplogIndex) -> usize {
    oplog
        .iter()
        .filter(|entry| entry.oplog_index > after)
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .count()
}

/// The `http::client::send` `Start` entries after `after`.
fn send_starts_after(oplog: &[PublicOplogEntryWithIndex], after: OplogIndex) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if entry.oplog_index > after && start.function_name == "http::client::send" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

/// Interrupting a worker while the guest is parked in a still-pending P3 HTTP
/// response wait must deliver the interrupt promptly: the parked send races
/// the worker's interrupt signal, abandons its durable call handle (leaving
/// the `Start` incomplete for replay) and unwinds the event loop cooperatively
/// with the interrupt, aborting the in-flight request. The caller gets the
/// regular interruption error. After resume, the retained invocation is
/// retried live and completes against the now-responding server.
#[test]
#[tracing::instrument]
async fn interrupt_while_parked_in_p3_http_response_wait(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = ParkedResponseServer::start().await;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;
    let before_invocation = wait_for_finished_initialization(&executor, &client).await?;

    let fiber = executor.spawn_invoke_and_await(
        &client.component,
        &client.agent_id,
        "get_and_read_body_chunked",
        data_value!(),
    );
    recv_request_event(&mut http_server.request_rx).await?;
    let parked = wait_for_parked_send(&executor, &client, before_invocation).await?;

    interrupt_parked_send(
        &executor,
        &client,
        &mut http_server,
        fiber,
        before_invocation,
        &parked,
    )
    .await?;

    resume_parked_invocation(
        &executor,
        &client,
        &mut http_server,
        before_invocation,
        &parked,
    )
    .await?;

    let result2 = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_and_read_body_chunked",
            data_value!(),
        )
        .await?;
    assert_eq!(result2, "200 hi");

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    http_server.task.abort();

    Ok(())
}

/// Commits the live oplog until the agent initialization finished, and returns the last index
/// at that point.
async fn wait_for_finished_initialization(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
) -> anyhow::Result<OplogIndex> {
    within(
        SETTLE_TIMEOUT,
        "the agent initialization to finish",
        async {
            loop {
                executor.commit_oplog(&client.worker_id.agent_id).await?;
                let oplog = executor
                    .get_oplog(&client.worker_id, OplogIndex::INITIAL)
                    .await?;
                if oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                }) {
                    break Ok::<_, anyhow::Error>(
                        oplog
                            .last()
                            .map(|entry| entry.oplog_index)
                            .unwrap_or(OplogIndex::INITIAL),
                    );
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        },
    )
    .await?
}

/// Request arrival alone does not prove that the durable send is still open. Commits the live
/// oplog until the send `Start` is visible under one unfinished retained invocation.
async fn wait_for_parked_send(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    before_invocation: OplogIndex,
) -> anyhow::Result<ParkedSend> {
    within(SETTLE_TIMEOUT, "the parked send Start", async {
        loop {
            executor.commit_oplog(&client.worker_id.agent_id).await?;
            let oplog = executor
                .get_oplog(&client.worker_id, OplogIndex::INITIAL)
                .await?;
            let terminal_starts = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => Some(end.start_index),
                    PublicOplogEntry::Cancelled(cancelled) => Some(cancelled.start_index),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            let send_starts = send_starts_after(&oplog, before_invocation);
            let invocation_starts = invocation_starts_after(&oplog, before_invocation);
            let invocation_finished = finished_count_after(&oplog, before_invocation);
            if send_starts.len() == 1
                && !terminal_starts.contains(&send_starts[0])
                && invocation_starts.len() == 1
                && invocation_finished == 0
            {
                break Ok::<_, anyhow::Error>(ParkedSend {
                    send_start: send_starts[0],
                    invocation_start: invocation_starts[0],
                });
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

/// Interrupts the worker while the send is parked, and checks that the caller gets the
/// interruption error, the request connection is aborted and the send `Start` stays open under
/// the same unfinished invocation.
async fn interrupt_parked_send(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    http_server: &mut ParkedResponseServer,
    fiber: JoinHandle<anyhow::Result<AgentResult>>,
    before_invocation: OplogIndex,
    parked: &ParkedSend,
) -> anyhow::Result<()> {
    executor.interrupt(&client.worker_id).await?;

    let error = fiber
        .await?
        .expect_err("the interrupted invocation must fail");
    assert_worker_error!(
        error,
        WorkerExecutorError::Runtime { details } if details.contains("Interrupted via the Golem API"),
        "the parked invocation fails with the interruption"
    );

    executor
        .wait_for_status(
            &client.worker_id,
            AgentStatus::Interrupted,
            INTERRUPT_TIMEOUT,
        )
        .await?;

    assert!(
        recv_close_event(&mut http_server.closed_rx).await?,
        "interrupting the worker must abort the in-flight HTTP request connection"
    );
    let before_resume = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    let send_start = parked.send_start;
    // The captured send Start has no End and no Cancelled before the resume.
    OplogRules::of(&before_resume)
        .calls(Calls::at(&[send_start]))
        .each_has(Terminals::none())
        .check();
    assert_eq!(
        invocation_starts_after(&before_resume, before_invocation),
        vec![parked.invocation_start],
        "the retained invocation identity must not change before resume"
    );
    assert_eq!(
        finished_count_after(&before_resume, before_invocation),
        0,
        "the retained invocation must remain unfinished before resume"
    );
    Ok(())
}

/// Resuming the worker retries the interrupted invocation live; the server responds this time.
/// Checks that the original invocation finishes and settles the captured send `Start`.
async fn resume_parked_invocation(
    executor: &TestWorkerExecutor,
    client: &HttpClient,
    http_server: &mut ParkedResponseServer,
    before_invocation: OplogIndex,
    parked: &ParkedSend,
) -> anyhow::Result<()> {
    executor.resume(&client.worker_id, false).await?;
    within(
        SETTLE_TIMEOUT,
        "the retained invocation to reconnect",
        http_server.replayed_rx.recv(),
    )
    .await?
    .ok_or_else(|| {
        anyhow::anyhow!("http server stopped before the retained invocation reconnected")
    })?;
    executor
        .wait_for_status(&client.worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;

    let after_resume = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        invocation_starts_after(&after_resume, before_invocation),
        vec![parked.invocation_start],
        "resume must continue the original retained invocation before fresh work"
    );
    assert_eq!(
        finished_count_after(&after_resume, before_invocation),
        1,
        "the retained invocation must record one terminal before fresh work"
    );
    let send_start = parked.send_start;
    let send_starts = send_starts_after(&after_resume, before_invocation);
    let revert_regions = after_resume
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Revert(revert) => Some(revert.dropped_region.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        send_starts,
        vec![send_start],
        "replay must settle the captured send Start without inventing another identity"
    );
    // The retained replay of the captured send Start carries the End, and no Cancelled.
    OplogRules::of(&after_resume)
        .calls(Calls::at(&[send_start]))
        .each_has(Terminals::at_least(1).ends_only().no_cancelled())
        .check();
    assert!(
        revert_regions
            .iter()
            .all(|region| !region.contains(send_start)),
        "the settled send Start must be in retained history"
    );
    Ok(())
}

/// Dropping the P3 response body stream after a partial read must stop the
/// consume-body task and release the pooled-connection permits instead of
/// keeping the host pinned on unread bytes.
#[test]
#[tracing::instrument]
async fn outgoing_http_body_stream_drop_releases_connection_permit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_http_client_config(
        deps,
        &context,
        HttpClientConfig::Enabled(HttpClientEnabledConfig {
            max_idle_per_host: 1,
            max_connections_per_host: 1,
            max_total_connections: 1,
            ..Default::default()
        }),
    )
    .await?;

    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = watch::channel(false);

    let http_server = RawHttpServer::serve(request_tx.clone(), move |mut stream| {
        let request_tx = request_tx.clone();
        let mut release_rx = release_rx.clone();
        async move {
            let request = read_request_headers(&mut stream).await?;
            anyhow::ensure!(
                request.starts_with(b"GET /slow-body "),
                "unexpected request: {}",
                String::from_utf8_lossy(&request)
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1048576\r\n\r\nhello")
                .await?;
            stream.flush().await?;
            let _ = request_tx.send(Ok(()));
            let _ = release_rx.changed().await;
            Ok(())
        }
    })
    .await?;

    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_and_drop_body_after_first_chunk",
            data_value!(),
        )
        .await?;
    assert_partial_body_drop_result(&result);
    recv_request_event(&mut request_rx).await?;
    let _ = release_tx.send(true);

    // The pool allows one connection: the second live request only completes when the dropped
    // body released its permit.
    let result2_live = within(
        SHORT_CALL_TIMEOUT,
        "the second live partial body read",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_and_drop_body_after_first_chunk",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_partial_body_drop_result(&result2_live);
    recv_request_event(&mut request_rx).await?;

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let result3_after_restart = within(
        SHORT_CALL_TIMEOUT,
        "the partial body read after the restart",
        executor.invoke_and_await_agent(
            &client.component,
            &client.agent_id,
            "get_and_drop_body_after_first_chunk",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_partial_body_drop_result(&result3_after_restart);
    recv_request_event(&mut request_rx).await?;

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

/// G8 regression: the request-body transmission result of a P3 `client::send`
/// is recorded durably and replays to the guest unchanged. The guest posts a
/// body shorter than its declared `content-length`, which deterministically
/// fails the transmission future with `HttpRequestBodySize`; that error must
/// be observed live (recorded), and the restarted worker must replay the
/// invocation — including the recorded `body-transmission` entries — and see
/// the same error again on a fresh live invocation.
#[test]
#[tracing::instrument]
async fn outgoing_http_request_body_transmission_error_is_recorded_and_replayed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    // Respond immediately without reading the request body, so the
    // response head can arrive while the (short) upload is still open.
    let route = Router::new().route("/", post(|| async { "ok" }));
    let http_server = LocalHttpServer::serve(route).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "post_with_short_body_transmission_error",
            data_value!(),
        )
        .await?;
    assert!(
        result.contains("transmit=Err(ErrorCode::HttpRequestBodySize(Some(5)))"),
        "the live transmission future must observe the content-length mismatch, got: {result}"
    );

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    // Restart and invoke again: the first invocation — including the recorded
    // `body-transmission` Start/End — replays fully before the second runs
    // live. Replay fails with an unexpected-oplog-entry error if the
    // transmission entries are not claimed at the same positions, and the
    // replayed guest awaits the transmission future, so it must resolve from
    // the recorded terminal for the replay to complete at all.
    let executor = executor.restart(Teardown::Drop).await?;

    let result2 = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "post_with_short_body_transmission_error",
            data_value!(),
        )
        .await?;
    assert!(
        result2.contains("transmit=Err(ErrorCode::HttpRequestBodySize(Some(5)))"),
        "the post-restart transmission future must observe the same recorded error, got: {result2}"
    );

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

fn is_http_send(request: &HostRequest) -> bool {
    matches!(request, HostRequest::P3HttpClientSend(_))
}

/// Starts an executor that stores every `Start` request in blob storage, where `outage` can make
/// the HTTP send requests unavailable.
async fn start_with_send_request_outage(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    outage: &Arc<RequestPayloadOutage>,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            wrap_blob_storage: Some(outage.clone().wrap_blob_storage()),
            ..TestExecutorOverrides::configured(|config| config.oplog.max_payload_size = 1)
        },
    )
    .await
}

/// A `client::send` failing with a *permanent* `ErrorCode` (a TLS handshake
/// against a plain-HTTP server) must be recorded durably: the guest observes
/// the error exactly once live (permanent HTTP errors are not retried at the
/// worker level, so the server sees a single connection), the oplog contains a
/// completed `Start`/`End` pair for the send, and after a restart the recorded
/// invocation replays the same `ErrorCode` even when the Start request payload
/// is unavailable, without any new network attempt.
#[test]
#[tracing::instrument]
async fn outgoing_http_send_permanent_error_is_recorded_and_replayed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(RequestPayloadOutage::new(is_http_send));
    let executor = start_with_send_request_outage(deps, &context, &outage).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_in_server = accepted.clone();

    let http_server = spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepted_in_server.fetch_add(1, Ordering::SeqCst);
                spawn(async move {
                    // Answer the TLS ClientHello with plain-HTTP bytes: rustls
                    // rejects them as an invalid TLS message, which maps to the
                    // permanent `TlsProtocolError`. Keep the socket open until
                    // the client closes so the guest observes the bogus TLS
                    // bytes rather than a connection reset (which would be
                    // classified as transient and retried).
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                        .await;
                    let _ = stream.flush().await;
                    let _ = wait_for_peer_close(&mut stream).await;
                });
            }
        }
        .in_current_span(),
    );

    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        HashMap::from([("PORT".to_string(), host_http_port.to_string())]),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "send_with_permanent_error",
            data_value!(),
        )
        .await?;
    assert_eq!(
        result, "send-error(ErrorCode::TlsProtocolError)",
        "the live send must fail with the exact permanent TLS ErrorCode the bogus TLS bytes \
         are classified as"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "a permanent send error must not be retried at the worker level"
    );

    // The failed send must be durable: a completed `Start`(http::client::send)
    // with a matching `End` carrying the recorded error, and no orphaned or
    // cancelled send `Start`.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .ended_calls("http::client::send", 1)
        .check();

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    // Restart: the recorded invocation (including the failed send) replays
    // from the oplog before the next invocation runs. The stored agent state
    // must be rebuilt to the same error string without any new connection to
    // the server.
    assert_eq!(
        outage.stored_requests(),
        1,
        "the HTTP send Start must have an external request payload"
    );
    outage.make_unavailable();
    let executor = executor.restart(Teardown::Drop).await?;

    let stored = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "stored_send_error",
            data_value!(),
        )
        .await?;
    assert_eq!(
        stored, result,
        "replay must rebuild the same recorded send error"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "replaying the failed send must not hit the network"
    );

    outage.make_available();
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

/// Replay roundtrip of a successful send: the guest performs a GET and stores
/// the full response — status, a distinctive response header, and the body —
/// in agent state. After an executor restart, the recorded invocation replays
/// from the oplog and must rebuild the identical status/header/body without
/// any new network request, even when the send's Start request payload is
/// unavailable.
#[test]
#[test_r::timeout("2m")]
#[tracing::instrument]
async fn outgoing_http_full_response_is_replayed_without_network(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    // The guest reads at most 1024 bytes. Exercise a frame with a retained suffix rather than
    // allowing a whole-frame destination buffer to mask incorrect read observation.
    let body = format!("{}end", "0123456789abcdef".repeat(257));
    let expected = format!("status=200;x-resp-test=distinctive-header-value;body={body}");
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(RequestPayloadOutage::new(is_http_send));
    let executor = start_with_send_request_outage(deps, &context, &outage).await?;

    let requests = Arc::new(AtomicUsize::new(0));
    let requests_in_server = requests.clone();

    let route = Router::new().route(
        "/full-response",
        get(move || {
            let requests = requests_in_server.clone();
            let body = body.clone();
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                ([("x-resp-test", "distinctive-header-value")], body)
            }
        }),
    );
    let http_server = LocalHttpServer::serve(route).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_and_store_full_response",
            data_value!(),
        )
        .await?;
    assert_eq!(result, expected);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // The send and its body consumption must be durable and complete.
    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .ended_calls("http::client::send", 1)
        .check();

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    // Restart: replaying the recorded invocation must rebuild the identical
    // stored status/header/body from the oplog without hitting the network,
    // and without reading the send's Start request.
    assert_eq!(
        outage.stored_requests(),
        1,
        "the HTTP send Start must have an external request payload"
    );
    outage.make_unavailable();
    let executor = executor.restart(Teardown::Drop).await?;

    let stored = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "stored_full_response",
            data_value!(),
        )
        .await?;
    assert_eq!(
        stored, result,
        "replay must rebuild the same recorded status, response header, and body"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "replaying the recorded send must not issue a new network request"
    );

    outage.make_available();
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

#[test]
#[test_r::timeout("2m")]
#[tracing::instrument]
async fn outgoing_http_ignored_trailers_replayed_without_network(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    ignored_trailers_replay(last_unique_id, deps, http_tests, "get_and_ignore_trailers").await
}

#[test]
#[test_r::timeout("2m")]
#[tracing::instrument]
async fn outgoing_http_cancelled_body_ignored_trailers_replayed_without_network(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    ignored_trailers_replay(
        last_unique_id,
        deps,
        http_tests,
        "get_and_cancel_body_ignoring_trailers",
    )
    .await
}

async fn ignored_trailers_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    method: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let cancel_body = method == "get_and_cancel_body_ignoring_trailers";
    let route = Router::new().route(
        "/full-response",
        get(move || {
            let requests = server_requests.clone();
            async move {
                let first =
                    Bytes::from(format!("{}-body", requests.fetch_add(1, Ordering::SeqCst)));
                if cancel_body {
                    axum::body::Body::from_stream(
                        futures::stream::once(async { Ok::<_, std::io::Error>(first) })
                            .chain(futures::stream::pending()),
                    )
                } else {
                    axum::body::Body::from(first)
                }
            }
        }),
    );
    let server = LocalHttpServer::serve(route).await?;
    let client =
        start_http_client(&executor, &context, http_tests, "HttpClient4", server.env()).await?;
    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            method,
            data_value!(),
        )
        .await?;
    assert_eq!(result, "status=200;x-resp-test=;body=0-body");

    // The invocation can settle after its caller got the result, so wait for the settlement.
    let invocation_id = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(m)
                    if m.method_name.replace('-', "_") == method =>
                {
                    Some(m.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("the method invocation started");
    let settled = |oplog: &[PublicOplogEntryWithIndex]| {
        oplog.iter().position(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationSettled(params)
                    if params.invocation_id == invocation_id)
        })
    };
    let (oplog, settled) = within(SETTLE_TIMEOUT, "the method invocation to settle", async {
        loop {
            let oplog = executor
                .get_oplog(&client.worker_id, OplogIndex::INITIAL)
                .await?;
            if let Some(settled) = settled(&oplog) {
                return Ok::<_, anyhow::Error>((oplog, settled));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    // One consume-body parent; with a cancelled body, a data read and a cancelled read persist.
    OplogRules::of(&oplog)
        .ended_calls("http::types::response::consume-body", 1)
        .check();
    let parents = partition_starts(&oplog, "http::types::response::consume-body");
    let chunks = partition_starts(&oplog, "http::types::response::consume-body-chunk");
    if cancel_body {
        OplogRules::of(&oplog)
            .ended_calls("http::types::response::consume-body-chunk", 2)
            .check();
        let cancelled = chunks.ended[1];
        let expected: HostResponse = HostResponseP3HttpClientConsumeBodyChunk {
            chunk: SerializableP3HttpBodyChunk::Cancelled,
        }
        .into();
        let response = oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::End(params) if params.start_index == cancelled => {
                    params.response.clone()
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(response, expected.into_typed_schema_value()?);
        assert!(completion_delivered_index(&oplog, cancelled).is_some());
    }

    // The unconsumed trailers leave the parent End without a completion marker, before the
    // invocation settles.
    let parent = parents.ended[0];
    assert!(
        !oplog.iter().any(|entry| match &entry.entry {
            PublicOplogEntry::CompletionDelivered(params) => params.start_index == parent,
            PublicOplogEntry::CompletionDiscarded(params) => params.start_index == parent,
            _ => false,
        }),
        "the unconsumed trailers must leave a markerless parent End"
    );
    let end = oplog
        .iter()
        .position(|entry| {
            matches!(&entry.entry,
        PublicOplogEntry::End(params) if params.start_index == parent)
        })
        .unwrap();
    assert!(
        end < settled,
        "the parent End at {end} is recorded before the invocation settles at {settled}"
    );

    // Two restarts exercise both the original markerless tail and its later settlement.
    let mut executor = executor;
    for _ in 0..2 {
        executor = executor.restart(Teardown::Drop).await?;
        let stored = executor
            .invoke_and_await_typed::<String>(
                &client.component,
                &client.agent_id,
                "stored_full_response",
                data_value!(),
            )
            .await?;
        assert_eq!(stored, result);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let replayed = executor
            .get_oplog(&client.worker_id, OplogIndex::INITIAL)
            .await?;
        for start in &chunks.ended {
            assert_eq!(
                replayed
                    .iter()
                    .filter(|entry| match &entry.entry {
                        PublicOplogEntry::CompletionDelivered(params) =>
                            params.start_index == *start,
                        PublicOplogEntry::CompletionDiscarded(params) =>
                            params.start_index == *start,
                        _ => false,
                    })
                    .count(),
                1,
                "recovery must not duplicate the child's delivery marker"
            );
        }
        assert!(
            !replayed.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::CompletionDelivered(params) => params.start_index == parent,
                PublicOplogEntry::CompletionDiscarded(params) => params.start_index == parent,
                _ => false,
            }),
            "unobserved trailers must stay markerless"
        );
        executor.check_oplog_is_queryable(&client.worker_id).await?;
    }
    drop(executor);
    drop(server);
    Ok(())
}

#[test]
#[tracing::instrument]
async fn outgoing_http_contains_idempotency_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();

    let route = Router::new().route(
        "/post-example",
        post(move |headers: HeaderMap| {
            let requests = server_requests.clone();
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                let idempotency_key = headers
                    .get("idempotency-key")
                    .map(|h| h.to_str().unwrap().to_string());
                let idempotency_key_str = idempotency_key.map(|i| i.to_string());
                json!({
                    "percentage": 0.0,
                    "message": idempotency_key_str
                })
                .to_string()
            }
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient2",
        http_server.env(),
    )
    .await?;

    let key = IdempotencyKey::new("177db03d-3234-4a04-8d03-e8d042348abd".to_string());
    let result = executor
        .invoke_and_await_agent_with_key(
            &client.component,
            &client.agent_id,
            &key,
            "run",
            data_value!(),
        )
        .await?;

    let oplog = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .ended_calls("http::client::send", 1)
        .check();
    let sends = partition_starts(&oplog, "http::client::send");
    executor.check_oplog_is_queryable(&client.worker_id).await?;

    // The injected key is derived from the invocation idempotency key and the send's own
    // physical host-call `Start` index. Derive the expectation from that persisted index rather
    // than from a fixed position, because unrelated invocation bookkeeping may add or remove
    // entries before the send without changing this contract.
    let stored_key = executor
        .external_invocation_key(&client.worker_id.agent_id, &key, "run")
        .await?;
    let expected_key =
        IdempotencyKey::derived(&IdempotencyKey::new(stored_key.to_string()), sends.ended[0]);
    let expected_response = format!(
        "200 ExampleResponse {{ percentage: 0.0, message: Some(\"{}\") }}",
        expected_key.value
    );
    assert_eq!(result.into_typed::<String>()?, expected_response);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // After restart, the same invocation key returns the recorded result, which contains the
    // key echoed by the target, without another HTTP request. The fresh invocation below
    // exercises reconstruction.
    let executor = executor.restart(Teardown::Drop).await?;

    let replayed_result = executor
        .invoke_and_await_agent_with_key(
            &client.component,
            &client.agent_id,
            &key,
            "run",
            data_value!(),
        )
        .await?;
    assert_eq!(replayed_result.into_typed::<String>()?, expected_response);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // A fresh invocation after the restart replays the first invocation (including the durable
    // send) and then performs a new live request, which derives a different key from its own
    // durable call position.
    let fresh_result = executor
        .invoke_and_await_typed::<String>(&client.component, &client.agent_id, "run", data_value!())
        .await?;
    assert!(
        fresh_result.starts_with("200 ExampleResponse { percentage: 0.0, message: Some("),
        "unexpected response for the post-restart invocation: {fresh_result}"
    );
    assert_ne!(fresh_result, expected_response);
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

/// One request that the `/reservations` route of [`commits_random_key_before_dispatch`] received.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReservationRequest {
    idempotency_key: String,
    reservation: String,
}

#[test]
#[test_r::timeout("3m")]
async fn outgoing_http_commits_random_key_before_dispatch_with_an_explicit_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    commits_random_key_before_dispatch(last_unique_id, deps, http_tests, true).await
}

#[test]
#[test_r::timeout("3m")]
async fn outgoing_http_commits_random_key_before_dispatch_with_a_generated_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    commits_random_key_before_dispatch(last_unique_id, deps, http_tests, false).await
}

async fn commits_random_key_before_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    explicit_key: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // A threshold flush must not accidentally supply the pre-dispatch barrier.
    let config = OplogConfig {
        max_operations_before_commit: 100_000,
        ..Default::default()
    };
    let executor = start_with_oplog_config(deps, &context, Some(config)).await?;
    let effects = Arc::new(Mutex::new(HashSet::new()));
    let (arrived, mut requests) = mpsc::unbounded_channel();
    let route = {
        let effects = effects.clone();
        let first_attempt = Arc::new(AtomicBool::new(true));
        Router::new().route(
            "/reservations",
            post(move |headers: HeaderMap| {
                let effects = effects.clone();
                let arrived = arrived.clone();
                let first_attempt = first_attempt.clone();
                async move {
                    let key = headers["idempotency-key"].to_str().unwrap().to_string();
                    let reservation = headers["x-reservation-id"].to_str().unwrap().to_string();
                    effects.lock().unwrap().insert(key.clone());
                    arrived
                        .send(ReservationRequest {
                            idempotency_key: key,
                            reservation,
                        })
                        .unwrap();
                    if first_attempt.swap(false, Ordering::SeqCst) {
                        // The receiver applied the effect, but the executor sees no response.
                        std::future::pending::<()>().await;
                    }
                    http::StatusCode::NO_CONTENT
                }
            }),
        )
    };
    let server = LocalHttpServer::serve(route).await?;
    let client =
        start_http_client(&executor, &context, http_tests, "HttpClient", server.env()).await?;

    // The first attempt reaches the receiver, which never answers.
    let invocation_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &client.component,
            &client.agent_id,
            &invocation_key,
            "send_with_random_key",
            data_value!(explicit_key),
        )
        .await?;
    let first = within(
        SETTLE_TIMEOUT,
        "the first reservation request",
        requests.recv(),
    )
    .await?
    .unwrap();
    if explicit_key {
        assert_eq!(first.idempotency_key, first.reservation);
    }

    // The send Start and both random inputs are committed before the request is dispatched.
    // Read storage, not the live oplog handle, which also contains buffered entries.
    let stored = executor.stored_oplog(&client.worker_id.agent_id).await;
    let send = stored
        .iter()
        .position(|entry| {
            matches!(entry, OplogEntry::Start { function_name, .. }
            if function_name.to_string() == "http::client::send")
        })
        .expect("HTTP Start must be durable before the receiver observes the request");
    assert_eq!(
        stored[..send]
            .iter()
            .filter(|entry| {
                matches!(entry, OplogEntry::Start { function_name, .. }
            if function_name.to_string() == "random::random::get-random-u64")
            })
            .count(),
        2,
        "the random inputs must be in the committed prefix"
    );

    // Recovery resends the same request, and the receiver applies it once.
    let executor = executor.restart(Teardown::Drop).await?;
    let recovered = within(
        SETTLE_TIMEOUT,
        "the recovered invocation",
        executor.invoke_and_await_agent_with_key(
            &client.component,
            &client.agent_id,
            &invocation_key,
            "send_with_random_key",
            data_value!(explicit_key),
        ),
    )
    .await??
    .into_typed::<String>()?;
    let second = within(
        SETTLE_TIMEOUT,
        "the recovered reservation request",
        requests.recv(),
    )
    .await?
    .unwrap();
    assert_eq!(
        second, first,
        "recovery must preserve both the key and guest input"
    );
    assert_eq!(recovered, first.reservation);
    assert_eq!(
        effects.lock().unwrap().len(),
        1,
        "the receiver must apply one reservation"
    );

    // A fresh invocation sends a new key and applies a second reservation.
    let fresh = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "send_with_random_key",
            data_value!(explicit_key),
        )
        .await?;
    let third = within(
        SETTLE_TIMEOUT,
        "the fresh reservation request",
        requests.recv(),
    )
    .await?
    .unwrap();
    assert_ne!(
        third.idempotency_key, first.idempotency_key,
        "a fresh invocation needs a distinct key"
    );
    assert_eq!(fresh, third.reservation);
    assert_eq!(effects.lock().unwrap().len(), 2);
    executor.check_oplog_is_queryable(&client.worker_id).await?;
    drop(executor);
    drop(server);
    Ok(())
}

/// A guest task `spawn`ed during an invocation that performs its durable HTTP call only after
/// the export has returned is drained before the invocation settles: the durable `Start`/`End`
/// entries of the spawned task's `http::client::send` land *before* the invocation's
/// `AgentInvocationSettled` entry, which follows its `AgentInvocationFinished`, and the recorded
/// run replays successfully after a restart.
#[test]
#[tracing::instrument]
async fn spawned_guest_task_durable_call_lands_before_invocation_settled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let route = Router::new().route("/spawned", get(|| async { "spawned-response" }));
    let http_server = LocalHttpServer::serve(route).await?;
    let client = start_http_client(
        &executor,
        &context,
        http_tests,
        "HttpClient4",
        http_server.env(),
    )
    .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_in_spawned_task_after_return",
            data_value!(),
        )
        .await?;
    assert_eq!(result, "spawned");

    // The spawned task's durable send must be recorded *within* the method invocation: a
    // completed `Start`(http::client::send)/`End` pair between the method's
    // `AgentInvocationStarted` and its `AgentInvocationSettled` entry (there is also an earlier
    // agent-initialization invocation in the oplog, so anchor on the method's own window). The
    // invocation can settle after its caller got the result, so wait for the settlement.
    let (started_index, invocation_id) = executor
        .get_oplog(&client.worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|e| match &e.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(m)
                    if m.method_name.replace('-', "_") == "get_in_spawned_task_after_return" =>
                {
                    Some((e.oplog_index, m.invocation_id))
                }
                _ => None,
            },
            _ => None,
        })
        .expect("expected an AgentInvocationStarted entry for the method invocation");
    let settled_index = |oplog: &[PublicOplogEntryWithIndex]| {
        oplog.iter().find_map(|e| match &e.entry {
            PublicOplogEntry::AgentInvocationSettled(params)
                if params.invocation_id == invocation_id =>
            {
                Some(e.oplog_index)
            }
            _ => None,
        })
    };
    let (oplog, settled_index) = within(SETTLE_TIMEOUT, "the method invocation to settle", async {
        loop {
            let oplog = executor
                .get_oplog(&client.worker_id, OplogIndex::INITIAL)
                .await?;
            if let Some(settled_index) = settled_index(&oplog) {
                return Ok::<_, anyhow::Error>((oplog, settled_index));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let finished_index = oplog
        .iter()
        .find_map(|e| match &e.entry {
            PublicOplogEntry::AgentInvocationFinished(params)
                if params.invocation_id == invocation_id =>
            {
                Some(e.oplog_index)
            }
            _ => None,
        })
        .expect("expected an AgentInvocationFinished entry for the method invocation");
    assert!(finished_index < settled_index);
    let send_start_index = oplog
        .iter()
        .find_map(|e| match &e.entry {
            PublicOplogEntry::Start(params)
                if params.function_name == "http::client::send"
                    && e.oplog_index > started_index
                    && e.oplog_index < settled_index =>
            {
                Some(e.oplog_index)
            }
            _ => None,
        })
        .expect(
            "expected a durable http::client::send Start entry within the method invocation \
             window",
        );
    let send_end_index = oplog
        .iter()
        .find_map(|e| match &e.entry {
            PublicOplogEntry::End(params) if params.start_index == send_start_index => {
                Some(e.oplog_index)
            }
            _ => None,
        })
        .expect("expected a matching End entry for the spawned task's send");
    assert!(
        send_end_index < settled_index,
        "the spawned task's durable send must complete within the method invocation \
         (AgentInvocationStarted at {started_index}, Start at {send_start_index}, End at \
         {send_end_index}, AgentInvocationFinished at {finished_index}, AgentInvocationSettled \
         at {settled_index})"
    );

    // Restart the executor to force a full oplog replay of the recorded invocation (including
    // the spawned task's durable calls), then run a fresh live invocation on top of it.
    let executor = executor.restart(Teardown::Drop).await?;

    let replayed_result = executor
        .invoke_and_await_typed::<String>(
            &client.component,
            &client.agent_id,
            "get_in_spawned_task_after_return",
            data_value!(),
        )
        .await?;
    assert_eq!(replayed_result, "spawned");

    executor.check_oplog_is_queryable(&client.worker_id).await?;

    drop(executor);
    drop(http_server);

    Ok(())
}

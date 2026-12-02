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
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::host_functions::host_request_from_typed_schema_value;
use golem_common::model::oplog::payload::{
    HostRequestDurableStreamAppend, HostRequestDurableStreamWriterNew,
};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{IdempotencyKey, OwnedAgentId};
use golem_common::schema::IntoTypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::{AgentResult, TestDsl, poll_until};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start, start_with_overrides,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("external_durable_streams")]
    PrecompiledComponent
);

const READER_NEW: &str = "golem::agent::durable-streams::durable-stream-reader::new";
const READER_READ: &str = "golem::agent::durable-streams::durable-stream-reader::read";
const WRITER_NEW: &str = "golem::agent::durable-streams::durable-stream-writer::new";
const WRITER_APPEND: &str = "golem::agent::durable-streams::durable-stream-writer::append";
/// A fragment of the name of the durable timer host function.
const TIMER_WAIT: &str = "wait-for";

/// How often a test reads the oplog again while it waits for a delivered completion.
const DELIVERY_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// The delivery waits have no bound of their own; the test's `#[timeout]` bounds them.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
struct AppendAttempt {
    producer: String,
    epoch: String,
    sequence: String,
    body: Vec<u8>,
    close: bool,
}

struct Peer {
    reads: AtomicUsize,
    authenticated_requests: AtomicUsize,
    attempts: Mutex<Vec<AppendAttempt>>,
    effects: Mutex<Vec<AppendAttempt>>,
    hold_first_append: bool,
    accepted: Notify,
    release: Notify,
}

struct Server {
    peer: Arc<Peer>,
    url: String,
    _http_server: LocalHttpServer,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.peer.release.notify_waiters();
    }
}

impl Server {
    async fn start(hold_first_append: bool) -> anyhow::Result<Self> {
        let peer = Arc::new(Peer {
            reads: AtomicUsize::new(0),
            authenticated_requests: AtomicUsize::new(0),
            attempts: Mutex::new(Vec::new()),
            effects: Mutex::new(Vec::new()),
            hold_first_append,
            accepted: Notify::new(),
            release: Notify::new(),
        });
        let router = Router::new()
            .route("/stream", get(read).post(append))
            .with_state(peer.clone());
        let http_server = LocalHttpServer::serve(router).await?;
        let url = http_server.url("/stream");
        Ok(Self {
            peer,
            url,
            _http_server: http_server,
        })
    }
}

async fn read(
    State(peer): State<Arc<Peer>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    peer.reads.fetch_add(1, Ordering::SeqCst);
    if headers
        .get("authorization")
        .is_some_and(|value| value == "Bearer test-ds-secret")
    {
        peer.authenticated_requests.fetch_add(1, Ordering::SeqCst);
    }
    if query.get("hold").is_some_and(|hold| hold == "true") {
        peer.accepted.notify_one();
        peer.release.notified().await;
    }
    let offset = query.get("offset").map(String::as_str).unwrap_or("");
    let body = match offset {
        "-1" if query.get("bytes").is_some_and(|bytes| bytes == "true") => {
            return Response::builder()
                .header("content-type", "application/octet-stream")
                .header("stream-next-offset", "tail-opaque")
                .header("stream-up-to-date", "true")
                .header("stream-closed", "true")
                .body(Body::from(vec![0, 255, 17, 128, 3]))
                .unwrap();
        }
        "-1" if query
            .get("strings")
            .is_some_and(|strings| strings == "true") =>
        {
            r#"["alpha","βeta","gamma"]"#
        }
        "-1" if query.get("label").is_some_and(|label| label == "a") => r#"["branch-a"]"#,
        "-1" if query.get("label").is_some_and(|label| label == "b") => r#"["branch-b"]"#,
        "-1" => r#"[[7,3],9007199254740993,{"a":false}]"#,
        "now" | "tail-opaque" => "[]",
        _ => {
            return Response::builder()
                .status(StatusCode::GONE)
                .body(Body::empty())
                .unwrap();
        }
    };
    Response::builder()
        .header("content-type", "application/json")
        .header("stream-next-offset", "tail-opaque")
        .header("stream-up-to-date", "true")
        .header("stream-closed", "true")
        .body(Body::from(body))
        .unwrap()
}

async fn append(
    State(peer): State<Arc<Peer>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if headers
        .get("authorization")
        .is_some_and(|value| value == "Bearer test-ds-secret")
    {
        peer.authenticated_requests.fetch_add(1, Ordering::SeqCst);
    }
    let attempt = AppendAttempt {
        producer: headers["producer-id"].to_str().unwrap().to_owned(),
        epoch: headers["producer-epoch"].to_str().unwrap().to_owned(),
        sequence: headers["producer-seq"].to_str().unwrap().to_owned(),
        body: body.to_vec(),
        close: headers
            .get("stream-closed")
            .is_some_and(|value| value == "true"),
    };
    let first = {
        let mut attempts = peer.attempts.lock().unwrap();
        attempts.push(attempt.clone());
        attempts.len() == 1
    };
    let (duplicate, offset) = {
        let mut effects = peer.effects.lock().unwrap();
        let previous = effects.iter().position(|previous| {
            previous.producer == attempt.producer
                && previous.epoch == attempt.epoch
                && previous.sequence == attempt.sequence
        });
        if let Some(index) = previous {
            assert_eq!(
                effects[index], attempt,
                "a producer tuple must never change its payload or close flag"
            );
            (true, index + 1)
        } else {
            effects.push(attempt.clone());
            (false, effects.len())
        }
    };
    if (first && peer.hold_first_append) || query.get("hold").is_some_and(|hold| hold == "true") {
        peer.accepted.notify_one();
        peer.release.notified().await;
    }
    let mut response = Response::builder()
        .status(if duplicate {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::OK
        })
        .header("producer-epoch", attempt.epoch)
        .header("producer-seq", attempt.sequence);
    if !duplicate || attempt.close {
        response = response.header("stream-next-offset", format!("receipt-{offset}"));
    }
    if attempt.close {
        response = response.header("stream-closed", "true");
    }
    response.body(Body::empty()).unwrap()
}

/// The JSON items that the server answers to a read from offset `-1`, with their lexemes kept.
fn json_lexemes() -> Vec<String> {
    vec![
        "[7,3]".to_string(),
        "9007199254740993".to_string(),
        r#"{"a":false}"#.to_string(),
    ]
}

/// A started agent of the `external_durable_streams` component, and the server it reads and
/// appends to.
struct StreamFixture {
    server: Server,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    id: OwnedAgentId,
}

impl StreamFixture {
    /// Starts the server, then an executor with [`start`], and starts the
    /// `ExternalDurableStreams` agent `name`.
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        fixture: &PrecompiledComponent,
        hold_first_append: bool,
        name: &str,
    ) -> anyhow::Result<Self> {
        let server = Server::start(hold_first_append).await?;
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        Self::with_executor(
            server,
            &context,
            executor,
            fixture,
            agent_key!("ExternalDurableStreams", name),
        )
        .await
    }

    /// Stores `fixture` on `executor` and starts `agent`.
    async fn with_executor(
        server: Server,
        context: &TestContext,
        executor: TestWorkerExecutor,
        fixture: &PrecompiledComponent,
        agent: ParsedAgentKey,
    ) -> anyhow::Result<Self> {
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let id = executor.start_agent(&component.id, agent.clone()).await?;
        Ok(Self {
            server,
            executor,
            component,
            agent,
            id,
        })
    }
}

/// Reads `url` from the offset `now` with `consume_json`. The read makes one fresh HTTP request
/// and forces the reconstruction of `agent`.
async fn read_now(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    url: &str,
) -> anyhow::Result<AgentResult> {
    executor
        .invoke_and_await_agent(
            component,
            agent,
            "consume_json",
            data_value!(url.to_string(), "now", "catch-up", 1u32),
        )
        .await
}

/// Waits until a completion of a `function` call was delivered to the guest.
async fn wait_for_delivered(
    executor: &TestWorkerExecutor,
    id: &OwnedAgentId,
    function: &str,
) -> anyhow::Result<()> {
    poll_until(
        DELIVERY_TIMEOUT,
        DELIVERY_POLL_INTERVAL,
        format!("a delivered completion of {function}"),
        || async {
            executor.commit_oplog(&id.agent_id).await?;
            let history = executor.get_oplog(id, OplogIndex::INITIAL).await?;
            let starts: Vec<_> = history
                .starts_of(function)
                .iter()
                .map(|entry| entry.oplog_index)
                .collect();
            let delivered = history.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::CompletionDelivered(delivery) => {
                    starts.contains(&delivery.start_index)
                }
                _ => false,
            });
            Ok(if delivered {
                Ok(())
            } else {
                Err(format!("no delivered completion; starts: {starts:?}"))
            })
        },
    )
    .await
}

/// A fork point of the reader agent, and the HTTP reads that the forked invocation makes.
struct ForkCut {
    at: OplogIndex,
    additional_reads: usize,
}

#[test]
#[timeout("120s")]
async fn completed_read_replays_without_http_and_preserves_json_lexemes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        ..
    } = StreamFixture::start(deps, last_unique_id, fixture, false, "read-replay").await?;
    let expected = json_lexemes();
    let result = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "consume_json",
            data_value!(server.url.clone(), "-1", "catch-up", 10u32),
        )
        .await?;
    assert_eq!(result, Ok(expected.clone()));
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 1);
    let executor = executor.restart(Teardown::Drop).await?;
    let result = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "consume_json",
            data_value!(server.url.clone(), "-1", "catch-up", 10u32),
        )
        .await?;
    assert_eq!(result, Ok(expected));
    assert_eq!(
        server.peer.reads.load(Ordering::SeqCst),
        2,
        "one fresh call after restart, zero HTTP for completed replay"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn external_streams_forward_through_native_agent_rpc_and_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let StreamFixture {
        server,
        executor,
        component,
        agent: caller,
        ..
    } = StreamFixture::start(deps, last_unique_id, fixture, false, "forward-caller").await?;
    let source = agent_key!("ExternalDurableStreams", "forward-source");
    executor.start_agent(&component.id, source.clone()).await?;
    let json = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &caller,
            "consume_forwarded_json",
            data_value!("forward-source", format!("{}?strings=true", server.url)),
        )
        .await?;
    assert_eq!(
        json,
        Ok(vec!["alpha".into(), "βeta".into(), "gamma".into()])
    );
    let bytes = executor
        .invoke_and_await_typed::<Result<Vec<u8>, String>>(
            &component,
            &caller,
            "consume_forwarded_bytes",
            data_value!("forward-source", format!("{}?bytes=true", server.url)),
        )
        .await?;
    assert_eq!(bytes, Ok(vec![0, 255, 17, 128, 3]));
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 2);
    let executor = executor.restart(Teardown::Drop).await?;
    // Reconstruct both sides independently; only these two fresh reads may hit HTTP.
    for agent in [&caller, &source] {
        let result = read_now(&executor, &component, agent, &server.url)
            .await?
            .into_typed::<Result<Vec<String>, String>>()?;
        assert_eq!(result, Ok(vec![]));
    }
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 4);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn append_crash_after_remote_commit_reuses_tuple_and_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
        ..
    } = StreamFixture::start(deps, last_unique_id, fixture, true, "append-crash").await?;
    let pending = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "append_json",
        data_value!(
            server.url.clone(),
            "stable-writer",
            vec!["[7,3]".to_string(), "9007199254740993".to_string()],
            true
        ),
    );
    server.peer.accepted.notified().await;
    executor.commit_oplog(&id.agent_id).await?;
    executor.simulated_crash(&id).await?;
    let receipts = pending
        .await??
        .into_typed::<Result<Vec<Option<String>>, String>>()?;
    assert_eq!(receipts, Ok(vec![None, Some("receipt-2".to_string())]));
    {
        let attempts = server.peer.attempts.lock().unwrap();
        let effects = server.peer.effects.lock().unwrap();
        assert_eq!(
            attempts.len(),
            3,
            "one uncertain retry plus the next append"
        );
        assert_eq!(
            effects.len(),
            2,
            "the uncertain retry must not append a second message"
        );
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(effects[0].body, b"[[7,3]]");
        assert_eq!(effects[1].body, b"[9007199254740993]");
        assert_eq!(effects[0].sequence, "0");
        assert_eq!(effects[1].sequence, "1");
        assert!(!effects[0].close);
        assert!(effects[1].close);
    }
    let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let mut constructors = Vec::new();
    for entry in history.starts_of(WRITER_NEW) {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            unreachable!("starts_of selects Start entries")
        };
        let request = host_request_from_typed_schema_value(
            &start.function_name,
            start.request.clone().expect("constructor descriptor"),
        )
        .map_err(anyhow::Error::msg)?;
        constructors.push(
            HostRequestDurableStreamWriterNew::try_from(request).map_err(anyhow::Error::msg)?,
        );
    }
    let mut appends = Vec::new();
    for entry in history.starts_of(WRITER_APPEND) {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            unreachable!("starts_of selects Start entries")
        };
        let request = host_request_from_typed_schema_value(
            &start.function_name,
            start.request.clone().expect("compact append request"),
        )
        .map_err(anyhow::Error::msg)?;
        appends
            .push(HostRequestDurableStreamAppend::try_from(request).map_err(anyhow::Error::msg)?);
    }
    assert_eq!(
        constructors.len(),
        1,
        "replay recreates, not re-journals, the resource"
    );
    assert_eq!(constructors[0].options.url, server.url);
    assert_eq!(constructors[0].options.producer_id, "stable-writer");
    let resource_id = constructors[0]
        .options
        .resource_id(constructors[0].auth.as_ref())
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        appends.len(),
        2,
        "incomplete repair retains the original Start"
    );
    assert_eq!(appends[0].resource_id, resource_id);
    assert_eq!(appends[1].resource_id, resource_id);
    assert_eq!((appends[0].sequence, appends[1].sequence), (0, 1));
    let executor = executor.restart(Teardown::Drop).await?;
    // Force reconstruction with a read; no POST from either completed append may repeat.
    read_now(&executor, &component, &agent, &server.url).await?;
    assert_eq!(server.peer.attempts.lock().unwrap().len(), 3);
    Ok(())
}

#[test]
#[timeout("120s")]
#[ignore = "a same-key call on a fork must resolve to the copied invocation, but forks do not derive invocation IDs yet"]
async fn ordinary_forks_recover_exact_read_prefix_and_pending_batch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
        ..
    } = StreamFixture::with_executor(
        server,
        &context,
        executor,
        fixture,
        agent_key!("ExternalDurableStreams", "fork-reader"),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let parameters = data_value!(server.url.clone(), "-1", "catch-up", 10u32, 25u64);
    let expected = json_lexemes();
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<Result<Vec<String>, String>>(
                &component,
                &agent,
                &key,
                "consume_json_delayed",
                parameters.clone()
            )
            .await?,
        Ok(expected.clone())
    );
    let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let constructor_start = history
        .starts_of(READER_NEW)
        .first()
        .map(|entry| entry.oplog_index)
        .expect("reader constructor Start");
    let constructor_end = history
        .call(constructor_start)
        .ends
        .first()
        .map(|entry| entry.oplog_index)
        .expect("reader constructor End");
    let start_index = history
        .starts_of(READER_READ)
        .first()
        .map(|entry| entry.oplog_index)
        .expect("external read Start");
    let end_index = history
        .call(start_index)
        .ends
        .first()
        .map(|entry| entry.oplog_index)
        .expect("external read End");
    let buffered_cut = history
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if entry.oplog_index > end_index && start.function_name.contains(TIMER_WAIT) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("durable timer after first buffered item");
    for ForkCut {
        at,
        additional_reads,
    } in [
        ForkCut {
            at: constructor_start,
            additional_reads: 1,
        },
        ForkCut {
            at: constructor_end,
            additional_reads: 1,
        },
        ForkCut {
            at: start_index,
            additional_reads: 1,
        },
        ForkCut {
            at: end_index,
            additional_reads: 0,
        },
        ForkCut {
            at: buffered_cut,
            additional_reads: 0,
        },
    ] {
        let before = server.peer.reads.load(Ordering::SeqCst);
        let fork = executor.fork_worker(&id, at).await?;
        let result = executor
            .invoke_and_await_agent_by_id(
                &component,
                &fork,
                Some(&key),
                "consume_json_delayed",
                parameters.clone(),
            )
            .await?
            .into_typed::<Result<Vec<String>, String>>()?;
        assert_eq!(result, Ok(expected.clone()));
        assert_eq!(
            server.peer.reads.load(Ordering::SeqCst),
            before + additional_reads
        );
        assert!(
            server.peer.attempts.lock().unwrap().is_empty(),
            "Golem forks must not create or fork an external stream"
        );
    }
    Ok(())
}

/// Reads two labelled streams concurrently, holding the response of `a` when `hold_a`, else the
/// response of `b`, until the other completion was delivered to the guest.
async fn concurrent_reads_case(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    hold_a: bool,
) -> anyhow::Result<()> {
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
        ..
    } = StreamFixture::start(deps, last_unique_id, fixture, false, "concurrent-reads").await?;
    let url_a = format!("{}?label=a&hold={hold_a}", server.url);
    let url_b = format!("{}?label=b&hold={}", server.url, !hold_a);
    let pending = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "concurrent_reads",
        data_value!(url_a, url_b),
    );
    server.peer.accepted.notified().await;
    // Release the slower response only after the other completion reached the guest.
    wait_for_delivered(&executor, &id, READER_READ).await?;
    server.peer.release.notify_one();
    assert_eq!(
        pending
            .await??
            .into_typed::<Result<Vec<Vec<String>>, String>>()?,
        Ok(vec![
            vec!["\"branch-a\"".to_string()],
            vec!["\"branch-b\"".to_string()]
        ])
    );
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 2);
    let executor = executor.restart(Teardown::Drop).await?;
    read_now(&executor, &component, &agent, &server.url).await?;
    assert_eq!(
        server.peer.reads.load(Ordering::SeqCst),
        3,
        "completed concurrent replay must not reconnect either reader"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn concurrent_reads_keep_request_identity_in_both_completion_orders(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    concurrent_reads_case(deps, last_unique_id, fixture, true).await?;
    concurrent_reads_case(deps, last_unique_id, fixture, false).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn cancelled_append_retains_exact_pending_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        ..
    } = StreamFixture::start(deps, last_unique_id, fixture, true, "cancel-append").await?;
    let result = executor
        .invoke_and_await_typed::<Result<Vec<Option<String>>, String>>(
            &component,
            &agent,
            "cancelled_append",
            data_value!(server.url.clone(), "cancel-writer", 500u64),
        )
        .await?;
    assert_eq!(
        result,
        Ok(vec![
            Some("cancelled".into()),
            Some("DurableStreamErrorKind::SequenceConflict".into()),
            None,
            Some("receipt-2".into())
        ])
    );
    let attempts = server.peer.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0], attempts[1]);
    assert_eq!(attempts[0].body, br#"["original"]"#);
    assert_eq!(attempts[2].body, br#"["different"]"#);
    assert_eq!(attempts[2].sequence, "1");
    assert_eq!(server.peer.effects.lock().unwrap().len(), 2);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn authentication_stays_on_wire_and_completed_replay_skips_secret_fetch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let (secret_type, secret_value) = "test-ds-secret"
        .to_string()
        .into_typed_schema_value()?
        .into_parts();
    secrets.set_agent_secret(AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["bearer".into()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type,
        secret_value: Some(secret_value),
    });
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(secrets.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
        ..
    } = StreamFixture::with_executor(
        server,
        &context,
        executor,
        fixture,
        agent_key!("AuthenticatedDurableStreams", "auth"),
    )
    .await?;
    for method in ["read", "append"] {
        let result = executor
            .invoke_and_await_agent(&component, &agent, method, data_value!(server.url.clone()))
            .await?;
        if method == "read" {
            assert_eq!(
                result.into_typed::<Result<Vec<String>, String>>()?,
                Ok(json_lexemes())
            );
        } else {
            assert_eq!(
                result.into_typed::<Result<Option<String>, String>>()?,
                Ok(Some("receipt-1".into()))
            );
        }
    }
    assert_eq!(secrets.agent_secret_revision_calls(), 2);
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 2);
    let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert!(!serde_json::to_string(&history)?.contains("test-ds-secret"));
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "read", data_value!(server.url.clone()))
        .await?;
    assert_eq!(
        secrets.agent_secret_revision_calls(),
        3,
        "only the fresh read may fetch a secret"
    );
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 3);
    assert_eq!(server.peer.attempts.lock().unwrap().len(), 1);
    Ok(())
}

/// Appends with two writers concurrently, holding the append of `writer-a` when `hold_a`, else
/// the append of `writer-b`, until the other completion was delivered to the guest.
async fn concurrent_appends_case(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    hold_a: bool,
) -> anyhow::Result<()> {
    let StreamFixture {
        server,
        executor,
        component,
        agent,
        id,
        ..
    } = StreamFixture::start(deps, last_unique_id, fixture, false, "concurrent-appends").await?;
    let url_a = format!("{}?hold={hold_a}", server.url);
    let url_b = format!("{}?hold={}", server.url, !hold_a);
    let pending = executor.spawn_invoke_and_await(
        &component,
        &agent,
        "concurrent_appends",
        data_value!(url_a, url_b, "writer-a", "writer-b"),
    );
    server.peer.accepted.notified().await;
    wait_for_delivered(&executor, &id, WRITER_APPEND).await?;
    server.peer.release.notify_one();
    let result = pending
        .await??
        .into_typed::<Result<Vec<Option<String>>, String>>()?
        .map_err(anyhow::Error::msg)?;
    let expected: Vec<_> = {
        let effects = server.peer.effects.lock().unwrap();
        assert_eq!(effects.len(), 2);
        ["writer-a", "writer-b"]
            .iter()
            .map(|producer| {
                let index = effects
                    .iter()
                    .position(|effect| &effect.producer == producer)
                    .unwrap();
                let effect = &effects[index];
                assert_eq!(effect.sequence, "0");
                assert!(effect.close);
                assert_eq!(
                    effect.body,
                    if *producer == "writer-a" {
                        br#"["left"]"#.as_slice()
                    } else {
                        br#"["right"]"#.as_slice()
                    }
                );
                Some(format!("receipt-{}", index + 1))
            })
            .collect()
    };
    assert_eq!(result, expected);
    let executor = executor.restart(Teardown::Drop).await?;
    read_now(&executor, &component, &agent, &server.url).await?;
    assert_eq!(
        server.peer.attempts.lock().unwrap().len(),
        2,
        "completed append replay must not POST"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn concurrent_appends_keep_identity_in_both_completion_orders(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    concurrent_appends_case(deps, last_unique_id, fixture, true).await?;
    concurrent_appends_case(deps, last_unique_id, fixture, false).await?;
    Ok(())
}

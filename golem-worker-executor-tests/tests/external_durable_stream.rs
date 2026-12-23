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
use crate::unreadable_call_paths::{StoredOplogRows, decoded_after};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use golem_api_grpc::proto::golem::worker::invocation_session_result;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::host_functions::host_request_from_typed_schema_value;
use golem_common::model::oplog::payload::types::{SecretSubstitution, SecretSubstitutionLocation};
use golem_common::model::oplog::payload::{
    HostRequestDurableStreamAppend, HostRequestDurableStreamRead,
    HostRequestDurableStreamWriterOpen,
};
use golem_common::model::oplog::{
    AgentError, HostRequest, OplogEntry, OplogIndex, OplogPayload, PublicExternalToolResult,
    PublicOplogEntry,
};
use golem_common::model::tool::{SecretKeyScope, ToolName};
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentEvent, AgentStatus, IdempotencyKey, OwnedAgentId, PromiseId};
use golem_common::schema::schema_value::SecretOwner;
use golem_common::schema::{
    FromSchema, IntoTypedSchemaValue, NamedFieldType, SchemaGraph, SchemaType, SchemaValue,
    SecretValuePayload, TypedSchemaValue,
};
use golem_common::{agent_key, data_value};
use golem_component_host::extraction::extract_component_metadata;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::{AgentResult, SETTLE_TIMEOUT, TestDsl, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor::services::environment_state::EnvironmentStateService;
use golem_worker_executor::services::golem_config::{OplogConfig, SnapshotPolicy};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::snapshot_recovery_events::SNAPSHOT_RECOVERY_TIMEOUT;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, ToolDeployment, WorkerExecutorTestDependencies, assert_worker_error, start,
    start_with_overrides,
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

const READER_OPEN: &str = "golem::agent::durable-streams::durable-stream-reader::open";
const READER_READ: &str = "golem::agent::durable-streams::durable-stream-reader::read";
const WRITER_OPEN: &str = "golem::agent::durable-streams::durable-stream-writer::open";
const WRITER_APPEND: &str = "golem::agent::durable-streams::durable-stream-writer::append";
/// A fragment of the name of the durable timer host function.
const TIMER_WAIT: &str = "wait-for";

/// How often a test reads the oplog again while it waits for a delivered completion.
const DELIVERY_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// The delivery waits have no bound of their own; the test's `#[timeout]` bounds them.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(120);

#[path = "external_durable_stream_deadline.rs"]
mod deadline;

#[derive(Clone, Debug, PartialEq, Eq)]
struct AppendAttempt {
    producer: String,
    epoch: String,
    sequence: String,
    body: Vec<u8>,
    close: bool,
}

pub(crate) struct Peer {
    reads: AtomicUsize,
    pub(crate) authenticated_requests: AtomicUsize,
    pub(crate) read_authorization: Mutex<Vec<String>>,
    pub(crate) append_authorization: Mutex<Vec<String>>,
    attempts: Mutex<Vec<AppendAttempt>>,
    effects: Mutex<Vec<AppendAttempt>>,
    hold_first_append: bool,
    accepted: Notify,
    release: Notify,
}

pub(crate) struct Server {
    pub(crate) peer: Arc<Peer>,
    pub(crate) url: String,
    _http_server: LocalHttpServer,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.peer.release.notify_waiters();
    }
}

impl Server {
    pub(crate) async fn start(hold_first_append: bool) -> anyhow::Result<Self> {
        let peer = Arc::new(Peer {
            reads: AtomicUsize::new(0),
            authenticated_requests: AtomicUsize::new(0),
            read_authorization: Mutex::new(Vec::new()),
            append_authorization: Mutex::new(Vec::new()),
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
    let first = peer.reads.fetch_add(1, Ordering::SeqCst) == 0;
    peer.read_authorization
        .lock()
        .unwrap()
        .push(authorization(&headers));
    if headers
        .get("authorization")
        .is_some_and(|value| value == "Bearer test-ds-secret")
    {
        peer.authenticated_requests.fetch_add(1, Ordering::SeqCst);
    }
    if query.get("hold").is_some_and(|hold| hold == "true")
        || (first && query.get("hold_once").is_some_and(|hold| hold == "true"))
    {
        peer.accepted.notify_one();
        peer.release.notified().await;
    }
    if query.get("fail").is_some_and(|fail| fail == "true") {
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .body(Body::empty())
            .unwrap();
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
    peer.append_authorization
        .lock()
        .unwrap()
        .push(authorization(&headers));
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

/// The `authorization` header of a request, or an empty string when it has none.
fn authorization(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// An environment secret of `environment_id` at the path `bearer`, at its initial revision,
/// that holds `value`.
pub(crate) fn bearer_secret(
    environment_id: EnvironmentId,
    value: &str,
    url: &str,
) -> anyhow::Result<AgentSecret> {
    let (secret_type, secret_value) = value.to_string().into_typed_schema_value()?.into_parts();
    Ok(AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        destinations: vec![
            url::Url::parse(url)?
                .origin()
                .ascii_serialization()
                .parse()?,
        ],
        environment_id,
        path: CanonicalAgentSecretPath(vec!["bearer".into()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type,
        secret_value: Some(secret_value),
    })
}

/// Moves `secret` to its next revision, which holds `value`.
pub(crate) fn rotate(secret: &mut AgentSecret, value: &str) -> anyhow::Result<()> {
    secret.revision = secret.revision.next()?;
    secret.secret_value = Some(value.to_string().into_typed_schema_value()?.into_parts().1);
    Ok(())
}

/// Checks the public history, stored entries and payloads, and the shared log/span observer.
async fn assert_secret_absent(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
    marker: &str,
) -> anyhow::Result<()> {
    let history = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
    assert!(
        !serde_json::to_string(&history)?.contains(marker),
        "public oplog contains secret"
    );
    for entry in executor.stored_oplog(&worker.agent_id).await {
        let raw = golem_common::serialization::serialize(&entry).map_err(anyhow::Error::msg)?;
        assert!(
            !raw.windows(marker.len())
                .any(|part| part == marker.as_bytes()),
            "raw oplog contains secret"
        );
        let payload = match entry {
            OplogEntry::Start {
                request: Some(payload),
                ..
            } => {
                format!(
                    "{:?}",
                    executor.stored_payload(&worker.agent_id, payload).await?
                )
            }
            OplogEntry::End {
                response: Some(payload),
                ..
            }
            | OplogEntry::Cancelled {
                partial: Some(payload),
                ..
            } => {
                format!(
                    "{:?}",
                    executor.stored_payload(&worker.agent_id, payload).await?
                )
            }
            _ => continue,
        };
        assert!(!payload.contains(marker), "stored payload contains secret");
    }
    crate::scope_cards::secret_egress::assert_no_logged_secret(marker);
    Ok(())
}

/// The JSON items that the server answers to a read from offset `-1`, with their lexemes kept.
pub(crate) fn json_lexemes() -> Vec<String> {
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
    for entry in history.starts_of(WRITER_OPEN) {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            unreachable!("starts_of selects Start entries")
        };
        let request = host_request_from_typed_schema_value(
            &start.function_name,
            start.request.clone().expect("constructor descriptor"),
        )
        .map_err(anyhow::Error::msg)?;
        constructors.push(
            HostRequestDurableStreamWriterOpen::try_from(request).map_err(anyhow::Error::msg)?,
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
        .starts_of(READER_OPEN)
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
async fn stream_auth_uses_hold_not_reveal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    secrets.set_agent_secret(bearer_secret(
        context.default_environment_id,
        "hold-only-token",
        &server.url,
    )?);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .update_agent_provision_config("AuthenticatedDurableStreams", |config| {
            config
                .initial_permissions
                .lower_bound
                .negative
                .push("secret(?env) @ * : reveal : bearer".parse().unwrap());
        })
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "hold-only");
    let read = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "read",
            data_value!(server.url.clone()),
        )
        .await?;
    let append = executor
        .invoke_and_await_typed::<Result<Option<String>, String>>(
            &component,
            &agent,
            "append",
            data_value!(server.url.clone()),
        )
        .await?;
    assert_eq!(read, Ok(json_lexemes()));
    assert_eq!(append, Ok(Some("receipt-1".into())));
    assert_eq!(
        *server.peer.read_authorization.lock().unwrap(),
        ["Bearer hold-only-token"]
    );
    assert_eq!(
        *server.peer.append_authorization.lock().unwrap(),
        ["Bearer hold-only-token"]
    );
    Ok(())
}

fn primary_stream_overrides(secrets: Arc<TestEnvironmentStateService>) -> TestExecutorOverrides {
    TestExecutorOverrides {
        environment_state_service: Some(secrets),
        configure: Some(Arc::new(|runtime| {
            runtime.oplog = OplogConfig {
                indexed_storage_layers: 1,
                blob_storage_layers: 0,
                default_snapshotting: SnapshotPolicy::Disabled,
                ..Default::default()
            };
        })),
        ..Default::default()
    }
}

struct AuthReplayFixture {
    server: Server,
    context: TestContext,
    secrets: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
}

impl AuthReplayFixture {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        fixture: &PrecompiledComponent,
        name: &str,
    ) -> anyhow::Result<Self> {
        let server = Server::start(false).await?;
        let context = TestContext::new(last_unique_id);
        let secrets = Arc::new(TestEnvironmentStateService::default());
        secrets.set_agent_secret(bearer_secret(
            context.default_environment_id,
            "replay-metadata-token",
            &server.url,
        )?);
        let executor =
            start_with_overrides(deps, &context, primary_stream_overrides(secrets.clone())).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let agent = agent_key!("AuthenticatedDurableStreams", name);
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        Ok(Self {
            server,
            context,
            secrets,
            executor,
            component,
            agent,
            worker,
        })
    }
}

/// Changes only the substitution of a completed stream call while the executor is stopped.
async fn remove_recorded_stream_substitution(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    worker: &OwnedAgentId,
    call: &str,
) -> anyhow::Result<OplogIndex> {
    let stored = StoredOplogRows::open(deps, context, worker).await?;
    let entries = decoded_after(&stored.rows().await?, 0);
    let (index, mut entry) = entries.into_iter().find(|(_, entry)| {
        matches!(entry, OplogEntry::Start { function_name, .. } if function_name.to_string() == call)
    }).expect("the authenticated operation recorded a Start");
    let OplogEntry::Start {
        request: Some(payload),
        ..
    } = &mut entry
    else {
        unreachable!()
    };
    let OplogPayload::SerializedInline { bytes, .. } = payload else {
        panic!("the small stream request is stored inline");
    };
    let mut request =
        golem_common::serialization::decode::<HostRequest>(bytes).map_err(anyhow::Error::msg)?;
    let substitutions = match &mut request {
        HostRequest::DurableStreamRead(request) => &mut request.substitutions,
        HostRequest::DurableStreamAppend(request) => &mut request.substitutions,
        _ => panic!("expected a stream read or append request"),
    };
    assert_eq!(
        substitutions.len(),
        1,
        "the live call records successful auth"
    );
    substitutions.clear();
    *payload = OplogPayload::SerializedInline {
        bytes: golem_common::serialization::serialize(&request).map_err(anyhow::Error::msg)?,
        cached: None,
    };
    stored
        .replace(
            index,
            &golem_common::serialization::serialize(&entry).map_err(anyhow::Error::msg)?,
        )
        .await?;
    Ok(OplogIndex::from_u64(index))
}

#[test]
#[timeout("120s")]
async fn read_replay_rejects_missing_auth_substitution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let AuthReplayFixture {
        server,
        context,
        secrets,
        executor,
        component,
        agent,
        worker,
    } = AuthReplayFixture::start(deps, last_unique_id, fixture, "read-substitution").await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Vec<String>, String>>(
                &component,
                &agent,
                "read",
                data_value!(server.url.clone()),
            )
            .await?,
        Ok(json_lexemes())
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    executor.release().await?;
    let start = remove_recorded_stream_substitution(deps, &context, &worker, READER_READ).await?;
    let owners_before = secrets.environment_owner_calls();
    let lookups_before = secrets.agent_secret_revision_calls();
    let executor =
        start_with_overrides(deps, &context, primary_stream_overrides(secrets.clone())).await?;
    let error = within(
        SETTLE_TIMEOUT,
        "read replay rejects inconsistent auth metadata",
        executor.invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!()),
    )
    .await?
    .expect_err("corrupt auth metadata must trap, not return a guest refusal");
    // Invocation failure exposes this replay divergence as InternalError text, not its
    // structured ReplayDivergence. Check the typed failure and the offending Start separately.
    assert_worker_error!(error,
        WorkerExecutorError::InvocationFailed { error: AgentError::InternalError(details), .. }
            if details == &format!("Unexpected oplog entry at {start}: expected matching stream read inputs, got different stream read inputs"),
        "read replay must report divergence at {start}");
    assert_eq!(secrets.environment_owner_calls(), owners_before);
    assert_eq!(secrets.agent_secret_revision_calls(), lookups_before);
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn append_replay_rejects_missing_auth_substitution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let AuthReplayFixture {
        server,
        context,
        secrets,
        executor,
        component,
        agent,
        worker,
    } = AuthReplayFixture::start(deps, last_unique_id, fixture, "append-substitution").await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Option<String>, String>>(
                &component,
                &agent,
                "append",
                data_value!(server.url.clone()),
            )
            .await?,
        Ok(Some("receipt-1".into()))
    );
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    executor.release().await?;
    let start = remove_recorded_stream_substitution(deps, &context, &worker, WRITER_APPEND).await?;
    let owners_before = secrets.environment_owner_calls();
    let lookups_before = secrets.agent_secret_revision_calls();
    let executor =
        start_with_overrides(deps, &context, primary_stream_overrides(secrets.clone())).await?;
    let error = within(
        SETTLE_TIMEOUT,
        "append replay rejects inconsistent auth metadata",
        executor.invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!()),
    )
    .await?
    .expect_err("corrupt auth metadata must trap, not return a guest refusal");
    // As with read replay, this invocation boundary exposes divergence as InternalError text.
    assert_worker_error!(error,
        WorkerExecutorError::InvocationFailed { error: AgentError::InternalError(details), .. }
            if details == &format!("Unexpected oplog entry at {start}: expected matching stream append inputs, got different stream append inputs"),
        "append replay must report divergence at {start}");
    assert_eq!(secrets.environment_owner_calls(), owners_before);
    assert_eq!(secrets.agent_secret_revision_calls(), lookups_before);
    assert_eq!(server.peer.attempts.lock().unwrap().len(), 1);
    assert_eq!(server.peer.effects.lock().unwrap().len(), 1);
    Ok(())
}

struct ToolAuthFixture {
    server: Server,
    context: TestContext,
    secrets: Arc<TestEnvironmentStateService>,
    secret: AgentSecret,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    type_id: TypeId,
    name: ToolName,
}

async fn stream_tool_fixture(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
) -> anyhow::Result<ToolAuthFixture> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::for_context(&context));
    let secret = bearer_secret(
        context.default_environment_id,
        "tool-stream-token",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", fixture.wasm_name)),
        false,
        true,
    )
    .await?;
    let mut deployment = ToolDeployment::new(context.account_id, &component)
        .tools(metadata.tools)
        .bound_to("ExternalDurableStreams")
        .build();
    let name = ToolName::try_from("stream-auth-probe").unwrap();
    let tool = deployment
        .registered_tools
        .get_mut(&name)
        .expect("the fixture exports the probe");
    let type_id = tool.type_id;
    tool.registration
        .configuration
        .binding
        .secret_keys_revealable = SecretKeyScope::Keys(Default::default());
    for grant in [
        "secret(?env) @ * : hold : bearer",
        "network() @ * : connect : *",
    ] {
        tool.registration
            .configuration
            .initial_permissions
            .lower_bound
            .positive
            .push(grant.parse().unwrap());
    }
    tool.registration.initial_card = Some(
        tool.registration
            .configuration
            .initial_permissions
            .to_polymorphic_card(),
    );
    secrets.set_tool_deployment(
        context.default_environment_id,
        component.id,
        component.revision,
        Some(deployment),
    );
    Ok(ToolAuthFixture {
        server,
        context,
        secrets,
        secret,
        executor,
        component,
        type_id,
        name,
    })
}

fn assert_tool_auth_refused(
    result: golem_api_grpc::proto::golem::worker::InvocationSessionResult,
) -> anyhow::Result<()> {
    let Some(invocation_session_result::Result::ToolResult(result)) = result.result else {
        anyhow::bail!("expected a tool result");
    };
    let result: PublicExternalToolResult = result.try_into().map_err(anyhow::Error::msg)?;
    let PublicExternalToolResult::Success(result) = result else {
        anyhow::bail!("tool failed: {result:?}");
    };
    let errors = Vec::<String>::from_value(result.result.expect("probe result").value())?;
    assert_eq!(errors.len(), 2);
    for error in errors {
        assert!(
            error.contains("DurableStreamErrorKind::PermissionDenied:"),
            "{error}"
        );
        assert!(error.contains("golem-egress-auth: hold:"), "{error}");
        assert!(!error.contains("tool-stream-token"));
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn standalone_stream_tool_fails_closed_before_secret_lookup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ToolAuthFixture {
        server,
        context,
        secrets,
        secret,
        executor,
        component,
        type_id,
        name,
    } = stream_tool_fixture(last_unique_id, deps, fixture).await?;
    let lookups_before = secrets.agent_secret_revision_calls();
    let cache_reads_before = secrets.agent_secret_cache_calls();
    let call = executor
        .standalone_tool(
            &component,
            type_id,
            name.as_str(),
            "probe",
            &IdempotencyKey::fresh(),
            authenticated_read_input(&server.url, secret.id, context.default_environment_id),
        )
        .await?;
    assert_tool_auth_refused(call.attach(&executor).await?.result().await?)?;
    assert_eq!(secrets.agent_secret_revision_calls(), lookups_before);
    assert_eq!(secrets.agent_secret_cache_calls(), cache_reads_before);
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn hosted_stream_tool_fails_closed_before_secret_lookup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let ToolAuthFixture {
        server,
        context,
        secrets,
        secret,
        executor,
        component,
        type_id,
        name,
    } = stream_tool_fixture(last_unique_id, deps, fixture).await?;
    let hosted = executor
        .start_agent(
            &component.id,
            agent_key!("ExternalDurableStreams", "hosted-tool-auth"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&hosted).await?.fingerprint;
    let lookups_before = secrets.agent_secret_revision_calls();
    let cache_reads_before = secrets.agent_secret_cache_calls();
    let call = executor
        .standalone_tool(
            &component,
            type_id,
            name.as_str(),
            "probe",
            &IdempotencyKey::fresh(),
            authenticated_read_input(&server.url, secret.id, context.default_environment_id),
        )
        .await?;
    let mut request = call.request;
    request.target = Some(golem_test_framework::dsl::invocation_session::id_target(
        &hosted,
    ));
    request.expected_callee_fingerprint = Some(fingerprint.0.into());
    request.external_tool.as_mut().unwrap().fresh_owner = false;
    assert_tool_auth_refused(executor.invoke_agent_session(request).await?)?;
    assert_eq!(secrets.agent_secret_revision_calls(), lookups_before);
    assert_eq!(secrets.agent_secret_cache_calls(), cache_reads_before);
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn overlapping_stream_reads_select_independent_revisions_across_rotation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "overlap-old-token",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "overlap-rotation");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let gate = executor
        .invoke_and_await_typed::<PromiseId>(&component, &agent, "create_gate", data_value!())
        .await?;
    let key = IdempotencyKey::fresh();
    let input = data_value!(format!("{}?hold_once=true", server.url), gate.clone());
    executor
        .invoke_agent_with_key(&component, &agent, &key, "overlapping_reads", input.clone())
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the first authenticated read reaches the peer",
        server.peer.accepted.notified(),
    )
    .await?;
    rotate(&mut secret, "overlap-new-token")?;
    secrets.set_agent_secret(secret);
    executor
        .complete_promise(&context.default_environment_id, &gate, Vec::new())
        .await?;
    poll_until(SETTLE_TIMEOUT, DELIVERY_POLL_INTERVAL, "the second read is delivered before releasing the first", || async {
        executor.commit_oplog(&worker.agent_id).await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let reads = history.starts_of(READER_READ);
        Ok(if reads.len() == 2 && history.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(delivery) if delivery.start_index == reads[1].oplog_index)) {
            Ok(())
        } else {
            Err("the second read has not been delivered".into())
        })
    }).await?;
    server.peer.release.notify_one();
    let result = executor
        .invoke_and_await_typed_with_key::<Result<Vec<Vec<u8>>, String>>(
            &component,
            &agent,
            &key,
            "overlapping_reads",
            input,
        )
        .await?;
    assert_eq!(
        result,
        Ok(vec![br#"[[7,3],9007199254740993,{"a":false}]"#.to_vec(); 2])
    );
    assert_eq!(
        *server.peer.read_authorization.lock().unwrap(),
        ["Bearer overlap-old-token", "Bearer overlap-new-token"]
    );
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    assert_eq!(history.starts_of(READER_OPEN).len(), 1);
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
        .await?;
    assert_eq!(
        server.peer.reads.load(Ordering::SeqCst),
        2,
        "completed overlapping reads replay without sends"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn stream_auth_requires_network_authority_even_at_an_allowed_destination(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    secrets.set_agent_secret(bearer_secret(
        context.default_environment_id,
        "network-token",
        &server.url,
    )?);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .update_agent_provision_config("AuthenticatedDurableStreams", |config| {
            config
                .initial_permissions
                .lower_bound
                .negative
                .push("network() @ * : connect : *".parse().unwrap());
        })
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "no-network");
    let read = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "read",
            data_value!(server.url.clone()),
        )
        .await?;
    let append = executor
        .invoke_and_await_typed::<Result<Option<String>, String>>(
            &component,
            &agent,
            "append",
            data_value!(server.url.clone()),
        )
        .await?;
    for error in [read.unwrap_err(), append.unwrap_err()] {
        assert!(
            error.contains("DurableStreamErrorKind::PermissionDenied:"),
            "{error}"
        );
        assert!(error.contains("golem-egress-auth: network:"), "{error}");
    }
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn live_snapshot_load_cannot_bypass_stream_secret_destinations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "snapshot-destination-token",
        &server.url,
    )?;
    secret.destinations = vec!["https://unrelated.example".parse()?];
    secrets.set_agent_secret(secret);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "snapshot-destinations");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_reader",
            data_value!(format!(
                "{}?load_writer=true&load_operations=true&load_read_only=true",
                server.url
            )),
        )
        .await?;
    let target = executor
        .update_component_with(&component.id, component.revision, None, None, Vec::new())
        .await?;
    executor
        .manual_update_worker(&worker, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker, target.revision, SETTLE_TIMEOUT)
        .await?;
    let observations = executor
        .invoke_and_await_typed::<Vec<String>>(
            &component,
            &agent,
            "snapshot_load_observations",
            data_value!(),
        )
        .await?;
    assert_eq!(observations.len(), 2);
    assert_eq!(observations[0], "reader and writer constructed");
    for error in &observations[1..] {
        assert!(error.contains("PermissionDenied"), "{error}");
        assert!(error.contains("golem-egress-auth: destination:"), "{error}");
    }
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn stream_auth_transport_failure_does_not_record_or_log_the_credential(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let marker = "v-gol1141-stream-transport";
    secrets.set_agent_secret(bearer_secret(
        context.default_environment_id,
        marker,
        &server.url,
    )?);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "transport-failure");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_reader",
            data_value!(format!("{}?fail=true", server.url)),
        )
        .await?;
    let error = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "read_open_reader",
            data_value!(),
        )
        .await?
        .unwrap_err();
    assert!(
        error.contains("DurableStreamErrorKind::Unavailable:"),
        "{error}"
    );
    assert!(!error.contains(marker));
    assert_eq!(
        *server.peer.read_authorization.lock().unwrap(),
        [format!("Bearer {marker}")]
    );
    assert_secret_absent(&executor, &worker, marker).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn stream_auth_refuses_schema_invalid_string_material(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let secret = bearer_secret(
        context.default_environment_id,
        "v-gol1141-stream-invalid-schema",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "invalid-schema");
    // Acquire the config handle before corrupting provider state, so only egress sees the mismatch.
    executor
        .invoke_and_await_typed::<Option<String>>(
            &component,
            &agent,
            "open_reader_url",
            data_value!(),
        )
        .await?;
    let mut malformed = secret.clone();
    malformed.secret_type = false.into_typed_schema_value()?.into_parts().0;
    secrets.set_agent_secret(malformed);
    let read = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "read",
            data_value!(server.url.clone()),
        )
        .await?;
    let append = executor
        .invoke_and_await_typed::<Result<Option<String>, String>>(
            &component,
            &agent,
            "append",
            data_value!(server.url.clone()),
        )
        .await?;
    for error in [read.unwrap_err(), append.unwrap_err()] {
        assert!(
            error.contains("DurableStreamErrorKind::PermissionDenied:"),
            "{error}"
        );
        assert!(
            error.contains("golem-egress-auth: deleted-revision:"),
            "{error}"
        );
        assert!(!error.contains("v-gol1141-stream-invalid-schema"));
        assert!(!error.contains("stored secret value is invalid"));
    }
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    secrets.set_agent_secret(secret);
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Vec<String>, String>>(
                &component,
                &agent,
                "read",
                data_value!(server.url.clone()),
            )
            .await?,
        Ok(json_lexemes())
    );
    assert_eq!(
        *server.peer.read_authorization.lock().unwrap(),
        ["Bearer v-gol1141-stream-invalid-schema"]
    );
    let worker = executor.start_agent(&component.id, agent).await?;
    assert_secret_absent(&executor, &worker, "v-gol1141-stream-invalid-schema").await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn retained_stream_handle_with_reveal_but_without_hold_cannot_authenticate(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    secrets.set_agent_secret(bearer_secret(
        context.default_environment_id,
        "reveal-only-token",
        &server.url,
    )?);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .update_agent_provision_config("AuthenticatedDurableStreams", |config| {
            config.initial_permissions.lower_bound.positive.push(
                "secret(test@golem/renamed-app/test-env) @ * : reveal : bearer"
                    .parse()
                    .unwrap(),
            );
            config.initial_permissions.lower_bound.negative.push(
                "secret(test@golem/renamed-app/test-env) @ * : hold : bearer"
                    .parse()
                    .unwrap(),
            );
        })
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "retained-without-hold");
    // Complete construction while hold is allowed, so the config handle is already retained.
    assert_eq!(
        executor
            .invoke_and_await_typed::<Option<String>>(
                &component,
                &agent,
                "open_reader_url",
                data_value!(),
            )
            .await?,
        None
    );
    secrets.set_environment_owner(
        context.default_environment_id,
        EnvironmentOwnerPattern::Environment {
            account: "test@golem".into(),
            application: "renamed-app".try_into().unwrap(),
            environment: "test-env".try_into().unwrap(),
        },
    );
    let read = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "read",
            data_value!(server.url.clone()),
        )
        .await?;
    let append = executor
        .invoke_and_await_typed::<Result<Option<String>, String>>(
            &component,
            &agent,
            "append",
            data_value!(server.url.clone()),
        )
        .await?;
    // The SDK exposes stream errors as text inside the typed Result.
    assert!(read.unwrap_err().contains("golem-egress-auth: hold:"));
    assert!(append.unwrap_err().contains("golem-egress-auth: hold:"));
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    assert!(server.peer.attempts.lock().unwrap().is_empty());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn stream_auth_rejects_wrong_and_empty_destinations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for destinations in [vec!["https://unrelated.example".parse()?], vec![]] {
        let server = Server::start(false).await?;
        let context = TestContext::new(last_unique_id);
        let secrets = Arc::new(TestEnvironmentStateService::default());
        let mut secret = bearer_secret(
            context.default_environment_id,
            "v-gol1141-stream-destination",
            &server.url,
        )?;
        let allowed_destinations = secret.destinations.clone();
        secret.destinations = destinations;
        secrets.set_agent_secret(secret.clone());
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                environment_state_service: Some(secrets.clone()),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let agent = agent_key!("AuthenticatedDurableStreams", "destinations");
        let read = executor
            .invoke_and_await_typed::<Result<Vec<String>, String>>(
                &component,
                &agent,
                "read",
                data_value!(server.url.clone()),
            )
            .await?;
        let append = executor
            .invoke_and_await_typed::<Result<Option<String>, String>>(
                &component,
                &agent,
                "append",
                data_value!(server.url.clone()),
            )
            .await?;
        // The SDK exposes the canonical stream error as text inside the typed Result.
        assert!(
            read.unwrap_err()
                .contains("golem-egress-auth: destination:")
        );
        assert!(
            append
                .unwrap_err()
                .contains("golem-egress-auth: destination:")
        );
        assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
        assert!(server.peer.attempts.lock().unwrap().is_empty());
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        assert_secret_absent(&executor, &worker, "v-gol1141-stream-destination").await?;
        rotate(&mut secret, "allowed-destination-token")?;
        secret.destinations = allowed_destinations;
        secrets.set_agent_secret(secret);
        assert_eq!(
            executor
                .invoke_and_await_typed::<Result<Vec<String>, String>>(
                    &component,
                    &agent,
                    "read",
                    data_value!(server.url.clone()),
                )
                .await?,
            Ok(json_lexemes())
        );
        assert_eq!(
            executor
                .invoke_and_await_typed::<Result<Option<String>, String>>(
                    &component,
                    &agent,
                    "append",
                    data_value!(server.url.clone()),
                )
                .await?,
            Ok(Some("receipt-1".into()))
        );
        assert_eq!(server.peer.reads.load(Ordering::SeqCst), 1);
        assert_eq!(server.peer.attempts.lock().unwrap().len(), 1);
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn deleted_stream_auth_refuses_incomplete_append_repair(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(true).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "v-gol1141-stream-deleted",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "deleted-repair");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    let input = data_value!(server.url.clone());
    executor
        .invoke_agent_with_key(&component, &agent, &key, "append", input.clone())
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the accepted append before deletion",
        server.peer.accepted.notified(),
    )
    .await?;
    executor.commit_oplog(&worker.agent_id).await?;
    rotate(&mut secret, "rotated-before-deletion")?;
    secrets.set_agent_secret(secret.clone());
    secrets.tombstone_agent_secret(secret.environment_id, &secret.path);
    let historical = secrets
        .get_agent_secret_revision(
            secret.environment_id,
            secret.owner.clone(),
            secret.id,
            secret.path.clone(),
            AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
            AgentSecretReadMode::Historical,
        )
        .await?
        .expect("tombstone retains historical material");
    assert_eq!(
        historical.secret_value,
        Some(SchemaValue::String("v-gol1141-stream-deleted".into()))
    );
    assert!(
        secrets
            .get_agent_secret_revision(
                secret.environment_id,
                secret.owner,
                secret.id,
                secret.path,
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                AgentSecretReadMode::Live,
            )
            .await?
            .is_none()
    );
    let executor = executor.restart(Teardown::Drop).await?;
    server.peer.release.notify_one();
    let result = executor
        .invoke_and_await_typed_with_key::<Result<Option<String>, String>>(
            &component, &agent, &key, "append", input,
        )
        .await?;
    assert!(
        result
            .unwrap_err()
            .contains("golem-egress-auth: deleted-revision:")
    );
    assert_eq!(
        server.peer.attempts.lock().unwrap().len(),
        1,
        "repair must not resend a deleted credential"
    );
    assert_eq!(server.peer.effects.lock().unwrap().len(), 1);
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    assert_eq!(
        history.starts_of(WRITER_APPEND).len(),
        1,
        "repair retains the original append Start"
    );
    assert_secret_absent(&executor, &worker, "v-gol1141-stream-deleted").await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn retained_stream_reader_selects_current_for_each_new_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "retained-old-token",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "retained-rotation");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "open_reader",
            data_value!(server.url.clone()),
        )
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Vec<String>, String>>(
                &component,
                &agent,
                "read_open_reader",
                data_value!(),
            )
            .await?,
        Ok(json_lexemes())
    );
    rotate(&mut secret, "retained-new-token")?;
    secrets.set_agent_secret(secret.clone());
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Vec<String>, String>>(
                &component,
                &agent,
                "read_open_reader",
                data_value!(),
            )
            .await?,
        Ok(json_lexemes())
    );
    assert_eq!(
        *server.peer.read_authorization.lock().unwrap(),
        ["Bearer retained-old-token", "Bearer retained-new-token"]
    );
    let executor = executor.restart(Teardown::Drop).await?;
    // This pure getter drives reconstruction without adding a live stream operation.
    assert_eq!(
        executor
            .invoke_and_await_typed::<Option<String>>(
                &component,
                &agent,
                "open_reader_url",
                data_value!(),
            )
            .await?,
        Some(server.url.clone())
    );
    assert_eq!(
        server.peer.reads.load(Ordering::SeqCst),
        2,
        "completed replay sends neither credential again"
    );
    rotate(&mut secret, "retained-latest-token")?;
    secrets.set_agent_secret(secret.clone());
    assert_eq!(
        executor
            .invoke_and_await_typed::<Result<Vec<String>, String>>(
                &component,
                &agent,
                "read_open_reader",
                data_value!(),
            )
            .await?,
        Ok(json_lexemes())
    );
    assert_eq!(
        *server.peer.read_authorization.lock().unwrap(),
        [
            "Bearer retained-old-token",
            "Bearer retained-new-token",
            "Bearer retained-latest-token"
        ]
    );
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    OplogShape::of(&history).assert_settled();
    assert_eq!(
        history.starts_of(READER_OPEN).len(),
        1,
        "the constructor descriptor stays recorded once"
    );
    let mut reads = Vec::new();
    for entry in executor.stored_oplog(&worker.agent_id).await {
        if let OplogEntry::Start {
            function_name,
            request: Some(request),
            ..
        } = entry
            && function_name == READER_READ.into()
        {
            let request = executor.stored_payload(&worker.agent_id, request).await?;
            reads
                .push(HostRequestDurableStreamRead::try_from(request).map_err(anyhow::Error::msg)?);
        }
    }
    assert_eq!(reads.len(), 3);
    for (read, revision) in reads.iter().zip([
        AgentSecretRevision::INITIAL,
        AgentSecretRevision::INITIAL.next()?,
        AgentSecretRevision::INITIAL.next()?.next()?,
    ]) {
        assert_eq!(read.auth.as_ref().unwrap().revision, Ok(revision));
        assert_eq!(
            read.substitutions,
            vec![SecretSubstitution {
                environment_id: context.default_environment_id,
                owner: SecretOwner::Environment,
                secret_id: secret.id.0,
                path: vec!["bearer".into()],
                revision,
                location: SecretSubstitutionLocation::Header("authorization".into()),
                auth: None,
                deployment_revision: None,
            }]
        );
        assert!(
            serde_json::to_string(&history)?
                .contains(&format!("‹secret bearer r{}›", revision.get())),
            "the public oplog renders a marker for each selected revision"
        );
    }
    assert_ne!(reads[0].resource_id, reads[1].resource_id);
    assert_ne!(reads[1].resource_id, reads[2].resource_id);
    // A retained constructor cannot keep an older revision's destinations or survive deletion.
    rotate(&mut secret, "retained-narrowed-token")?;
    secret.destinations.clear();
    secrets.set_agent_secret(secret.clone());
    let denied = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "read_open_reader",
            data_value!(),
        )
        .await?;
    assert!(
        denied
            .unwrap_err()
            .contains("golem-egress-auth: destination:")
    );
    secrets.tombstone_agent_secret(secret.environment_id, &secret.path);
    let deleted = executor
        .invoke_and_await_typed::<Result<Vec<String>, String>>(
            &component,
            &agent,
            "read_open_reader",
            data_value!(),
        )
        .await?;
    assert!(
        deleted
            .unwrap_err()
            .contains("golem-egress-auth: deleted-revision:")
    );
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 3);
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
        destinations: vec![
            url::Url::parse(&server.url)?
                .origin()
                .ascii_serialization()
                .parse()?,
        ],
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
    assert_eq!(
        secrets.agent_secret_revision_calls(),
        0,
        "the exact-revision cache supplies material"
    );
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 2);
    let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert!(!serde_json::to_string(&history)?.contains("test-ds-secret"));
    let owners_before_restart = secrets.environment_owner_calls();
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "read", data_value!(server.url.clone()))
        .await?;
    assert_eq!(
        secrets.agent_secret_revision_calls(),
        0,
        "completed replay does no fetch; the fresh read uses the exact-revision cache"
    );
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 3);
    assert_eq!(server.peer.attempts.lock().unwrap().len(), 1);
    assert_eq!(
        secrets.environment_owner_calls(),
        owners_before_restart + 3,
        "only the fresh constructor, operation selection and send resolve current ownership"
    );
    Ok(())
}

/// The owner of the foreign environment of
/// [`foreign_stream_auth_uses_current_owner_and_replays_without_lookups`], in `application`.
fn foreign_owner(application: &str) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: "test@golem".into(),
        application: application.try_into().unwrap(),
        environment: "foreign-env".try_into().unwrap(),
    }
}

/// The input of `consume_authenticated_json`: the stream `url`, and a reference to the secret
/// `secret_id` of `environment` at the path `bearer`. No `IntoSchema` type describes a secret
/// reference, so the schema value is built here.
fn authenticated_read_input(
    url: &str,
    secret_id: AgentSecretId,
    environment: EnvironmentId,
) -> TypedSchemaValue {
    TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![
            NamedFieldType {
                name: "url".into(),
                body: SchemaType::string(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "auth".into(),
                body: SchemaType::secret(Default::default()),
                metadata: Default::default(),
            },
        ])),
        SchemaValue::Record {
            fields: vec![
                SchemaValue::String(url.to_string()),
                SchemaValue::Secret(SecretValuePayload {
                    secret_id: secret_id.0,
                    environment_id: environment.0.into(),
                    owner: SecretOwner::Environment,
                    config_key: Some(vec!["bearer".into()]),
                    resolved_at: jiff::Timestamp::UNIX_EPOCH,
                    category: None,
                }),
            ],
        },
    )
}

#[test]
#[timeout("120s")]
async fn foreign_stream_auth_uses_current_owner_and_replays_without_lookups(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let foreign = EnvironmentId::new();
    let secret = bearer_secret(foreign, "test-ds-secret", &server.url)?;
    let secret_id = secret.id;
    secrets.set_agent_secret(secret);
    secrets.set_environment_owner(foreign, foreign_owner("foreign-app"));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .update_agent_provision_config("ExternalDurableStreams", |config| {
            for grant in [
                "secret(test@golem/foreign-app/foreign-env) @ * : hold : bearer",
                "secret(test@golem/foreign-app/foreign-env) @ * : reveal : bearer",
                "secret(test@golem/renamed-app/foreign-env) @ * : reveal : bearer",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant).unwrap());
            }
            for target in ["test-app/test-env", "renamed-app/foreign-env"] {
                config.initial_permissions.lower_bound.negative.push(
                    format!("secret(test@golem/{target}) @ * : hold : bearer")
                        .parse()
                        .unwrap(),
                );
            }
        })
        .store()
        .await?;
    let agent = agent_key!("ExternalDurableStreams", "foreign-auth");
    let input = || authenticated_read_input(&server.url, secret_id, foreign);

    executor
        .invoke_and_await_agent(&component, &agent, "open_authenticated_reader", input())
        .await?;
    let output = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "read_authenticated_reader",
            data_value!(),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    // The current owner of the foreign environment may hold the secret, so the read
    // authenticates.
    assert_eq!(output, Ok(json_lexemes()));
    assert_eq!(secrets.agent_secret_revision_calls(), 0);

    secrets.set_environment_owner(foreign, foreign_owner("renamed-app"));
    let denied = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "read_authenticated_reader",
            data_value!(),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    // After the rename, the agent may reveal but not hold the secret of the current owner, and the
    // denial comes before the secret material is fetched.
    assert!(denied.unwrap_err().contains("golem-egress-auth: hold:"));
    assert_eq!(
        secrets.agent_secret_revision_calls(),
        0,
        "deny before material fetch"
    );
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 1);

    let owners_before_restart = secrets.environment_owner_calls();
    let executor = executor.restart(Teardown::Drop).await?;
    let replay = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "consume_json",
            data_value!(server.url.clone(), "0", "catch-up", 0u32),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    // The completed replay of both reads looks up no owner, fetches no secret and sends no
    // request.
    assert_eq!(replay, Ok(vec![]));
    assert_eq!(secrets.environment_owner_calls(), owners_before_restart);
    assert_eq!(secrets.agent_secret_revision_calls(), 0);
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 1);
    Ok(())
}

/// An `AuthenticatedDurableStreams` agent whose reader was loaded from a snapshot and whose
/// in-flight read was repaired after a secret rotation and a restart.
struct SnapshotRepair {
    server: Server,
    context: TestContext,
    secrets: Arc<TestEnvironmentStateService>,
    /// The secret at the revision that the executor holds now.
    secret: AgentSecret,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
    /// The URL that the snapshot-loaded reader reads.
    url: String,
    /// The number of secret revision lookups before the restart.
    before_restart: usize,
}

/// Opens a reader whose snapshot is taken after the open, holds its next read at the server,
/// rotates the secret (and, with `replace_identity`, replaces its ID), restarts the executor
/// without snapshots, and repeats the read by its key. Checks that the repair fetches the
/// revision that the operation recorded before the snapshot, and sends its credential.
async fn repair_in_flight_read_after_rotation(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    replace_identity: bool,
) -> anyhow::Result<SnapshotRepair> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "snapshot-old-credential",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(secrets.clone()),
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "snapshot-rotation-repair");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let initial = executor
        .wait_for_snapshot_after(&worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let url = format!("{}?hold_once=true&load_writer=true", server.url);
    executor
        .invoke_and_await_agent(&component, &agent, "open_reader", data_value!(url.clone()))
        .await?;
    let snapshot = executor
        .wait_for_snapshot_after(&worker, initial, SETTLE_TIMEOUT)
        .await?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &key, "read_open_reader", data_value!())
        .await?;
    server.peer.accepted.notified().await;
    executor.commit_oplog(&worker.agent_id).await?;
    rotate(&mut secret, "snapshot-new-credential")?;
    if replace_identity {
        secret.id = AgentSecretId::new();
    }
    secrets.set_agent_secret(secret.clone());
    let before_restart = secrets.agent_secret_revision_lookups().len();
    // The held read is released only after the executor is gone, and the new executor takes no
    // snapshots, so the repair starts from the snapshot taken after the open.
    drop(executor);
    server.peer.release.notify_one();
    let mut recovery_overrides = overrides;
    recovery_overrides.configure = Some(Arc::new(|config| {
        config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
    }));
    let executor = start_with_overrides(deps, &context, recovery_overrides).await?;
    let mut events = executor.capture_output(&worker).await?;
    let repaired = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            "read_open_reader",
            data_value!(),
        )
        .await;
    if replace_identity {
        within(
            SNAPSHOT_RECOVERY_TIMEOUT,
            "the rejection of the snapshot's different secret identity",
            async {
                while let Some(event) = events.recv().await {
                    if let Ok(AgentEvent::SnapshotRecoveryFailed {
                        snapshot_index,
                        error,
                        ..
                    }) = AgentEvent::try_from(event)
                        && snapshot_index == snapshot
                    {
                        assert!(error.contains("different stream read inputs"), "{error}");
                        return;
                    }
                }
                panic!("Missing rejection of the snapshot's different secret identity");
            },
        )
        .await?;
    }
    let repaired = repaired?.into_typed::<Result<Vec<String>, String>>()?;

    // The repair answers the read with the revision that the operation recorded before the
    // snapshot: the snapshot load fetches nothing, and both sends carry the old credential.
    assert_eq!(repaired, Ok(json_lexemes()));
    assert_eq!(
        &secrets.agent_secret_revision_lookups()[before_restart..],
        &[(
            AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
            AgentSecretReadMode::Live
        )],
        "snapshot load must not fetch; repair uses the pre-snapshot operation descriptor"
    );
    assert_eq!(
        *server.peer.read_authorization.lock().unwrap(),
        vec![
            "Bearer snapshot-old-credential",
            "Bearer snapshot-old-credential",
        ]
    );
    Ok(SnapshotRepair {
        server,
        context,
        secrets,
        secret,
        executor,
        component,
        agent,
        worker,
        url,
        before_restart,
    })
}

/// Removes the owner of the environment, so the next read is refused, then restores the secret
/// and fails the next owner lookup once. Checks that the refusal fetches and sends nothing, that
/// the outage happens during the selection before the read's `Start`, and that the later
/// selection reads the current revision and sends the new credential.
async fn refused_selection_allows_later_authorized_selection(
    repair: &SnapshotRepair,
) -> anyhow::Result<()> {
    let SnapshotRepair {
        server,
        context,
        secrets,
        secret,
        executor,
        component,
        agent,
        worker,
        ..
    } = repair;
    let before_restart = repair.before_restart;
    secrets.remove_environment_owner(context.default_environment_id);
    let denied = executor
        .invoke_and_await_agent(component, agent, "read_open_reader", data_value!())
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    // Without an owner the read is refused after one lookup, and sends nothing.
    assert!(
        denied
            .unwrap_err()
            .contains("golem-egress-auth: deleted-revision:")
    );
    assert_eq!(
        secrets.agent_secret_revision_lookups().len(),
        before_restart + 1
    );
    assert_eq!(server.peer.read_authorization.lock().unwrap().len(), 2);

    secrets.set_agent_secret(secret.clone());
    let before_selection = executor
        .get_oplog(worker, OplogIndex::INITIAL)
        .await?
        .last()
        .expect("the completed read has an oplog")
        .oplog_index;
    let owners_before = secrets.environment_owner_calls();
    secrets.fail_next_environment_owner_lookups(1);
    let fresh_key = IdempotencyKey::fresh();
    let fresh = executor
        .invoke_and_await_agent_with_key(
            component,
            agent,
            &fresh_key,
            "read_open_reader",
            data_value!(),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    let suffix: Vec<_> = executor
        .get_oplog(worker, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| entry.oplog_index > before_selection)
        .collect();

    // The read succeeds after the injected owner-lookup outage.
    assert!(fresh.is_ok(), "{fresh:?}");
    assert!(secrets.environment_owner_calls() >= owners_before + 2);

    // The outage happens during the selection, which writes no `Start`, before the read's
    // `Start`.
    let starts = suffix.starts_of(READER_READ);
    assert_eq!(starts.len(), 1, "selection failure writes no Start");
    let retry_error = suffix
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::Error(_)))
        .expect("the injected owner-lookup outage must record a retry error");
    assert!(
        retry_error < starts[0].oplog_index,
        "the outage must occur during selection, before Start, not during send authorization"
    );

    // The later selection reads the current revision and sends the new credential.
    assert!(
        secrets.agent_secret_revision_lookups()[before_restart + 1..].is_empty(),
        "the fresh selection and send use the exact-current cache"
    );
    assert_eq!(
        server
            .peer
            .read_authorization
            .lock()
            .unwrap()
            .last()
            .unwrap(),
        "Bearer snapshot-new-credential"
    );
    Ok(())
}

/// Rotates the secret again and restarts the executor. Checks that the agent restores its
/// reader and writer from the snapshot without an owner lookup, a secret fetch or a send.
async fn snapshot_load_after_rotation_makes_no_lookups(
    repair: SnapshotRepair,
) -> anyhow::Result<()> {
    let SnapshotRepair {
        server,
        secrets,
        mut secret,
        executor,
        component,
        agent,
        worker,
        url,
        ..
    } = repair;
    rotate(&mut secret, "snapshot-later-credential")?;
    secrets.set_agent_secret(secret);
    let owners_before = secrets.environment_owner_calls();
    let fetches_before = secrets.agent_secret_revision_calls();
    let sends_before = server.peer.read_authorization.lock().unwrap().len();
    executor.commit_oplog(&worker.agent_id).await?;
    let executor = executor.restart(Teardown::Drop).await?;
    let restored = executor
        .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
        .await?
        .into_typed::<Option<String>>()?;
    assert_eq!(restored, Some(url), "the snapshot restores the open reader");
    let load_observations = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "snapshot_load_observations",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;

    // The snapshot load constructs the reader and writer without an owner lookup, a secret
    // fetch or a send.
    assert_eq!(load_observations, vec!["reader and writer constructed"]);
    assert_eq!(secrets.environment_owner_calls(), owners_before);
    assert_eq!(secrets.agent_secret_revision_calls(), fetches_before);
    assert_eq!(
        server.peer.read_authorization.lock().unwrap().len(),
        sends_before
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_loaded_reader_repairs_with_the_recorded_operation_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for replace_identity in [false, true] {
        let repair =
            repair_in_flight_read_after_rotation(deps, last_unique_id, fixture, replace_identity)
                .await?;
        if !replace_identity {
            refused_selection_allows_later_authorized_selection(&repair).await?;
            snapshot_load_after_rotation_makes_no_lookups(repair).await?;
        }
    }
    Ok(())
}

/// One run of [`snapshot_load_stream_constructors_authorize_only_in_live_manual_updates`].
#[derive(Clone, Copy, Debug)]
struct SnapshotLoadCase {
    /// Loads the snapshot in a live manual update instead of a recovery after a restart.
    manual_update: bool,
    /// Denies Reveal while retaining Hold, including during the live snapshot load.
    deny: bool,
    /// Snapshots every second invocation, so the recovery replays an invocation after the
    /// snapshot.
    replaying_suffix: bool,
}

/// Opens a reader and a writer whose snapshot load constructs them again, and loads the
/// snapshot as `case` says. Checks that only a live manual update authorizes the constructors,
/// and that no load sends a request.
async fn snapshot_load_case(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    case: SnapshotLoadCase,
) -> anyhow::Result<()> {
    let SnapshotLoadCase {
        manual_update,
        deny,
        replaying_suffix,
    } = case;
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    secrets.set_agent_secret(bearer_secret(
        context.default_environment_id,
        "snapshot-load-credential",
        &server.url,
    )?);
    let snapshot_every = if replaying_suffix { 2 } else { 1 };
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation {
                    count: snapshot_every,
                };
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .update_agent_provision_config("AuthenticatedDurableStreams", |config| {
            if deny {
                config.initial_permissions.lower_bound.negative.push(
                    parse_polymorphic_permission("secret(?env) @ * : reveal : bearer").unwrap(),
                );
            }
        })
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "snapshot-load-authorization");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let initial = if replaying_suffix {
        OplogIndex::INITIAL
    } else {
        executor
            .wait_for_snapshot_after(&worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
            .await?
    };
    let url = format!(
        "{}?load_writer=true&load_operations={}",
        server.url, !manual_update
    );
    executor
        .invoke_and_await_agent(&component, &agent, "open_reader", data_value!(url))
        .await?;
    let snapshot = executor
        .wait_for_snapshot_after(&worker, initial, SETTLE_TIMEOUT)
        .await?;
    if replaying_suffix {
        executor
            .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
            .await?;
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        // An invocation follows the snapshot and no later snapshot covers it, so the recovery
        // replays it.
        assert!(
            history
                .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
                .is_some_and(|index| index > snapshot),
            "{case:?}: an invocation starts after the snapshot"
        );
        assert!(
            history
                .snapshot_indexes()
                .iter()
                .all(|index| *index <= snapshot),
            "{case:?}: no snapshot after {snapshot}"
        );
    }
    let owners_before = secrets.environment_owner_calls();
    let fetches_before = secrets.agent_secret_revision_lookups().len();
    let executor = if manual_update {
        let target = executor
            .update_component_with(&component.id, component.revision, None, None, Vec::new())
            .await?;
        executor
            .manual_update_worker(&worker, target.revision, false)
            .await?;
        executor
            .wait_for_component_revision(&worker, target.revision, SETTLE_TIMEOUT)
            .await?;
        executor
    } else {
        executor.restart(Teardown::Drop).await?
    };
    let observations = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "snapshot_load_observations",
            data_value!(),
        )
        .await?
        .into_typed::<Vec<String>>()?;

    // Every load constructs the reader and the writer.
    assert_eq!(
        observations.first().map(String::as_str),
        Some("reader and writer constructed"),
        "{case:?}"
    );
    if manual_update {
        // A live manual update authorizes both constructors with Hold even when Reveal is denied.
        assert_eq!(observations.len(), 1, "{case:?}");
        assert_eq!(
            secrets.environment_owner_calls(),
            owners_before + 3,
            "live load admits the config handle, then checks both constructors"
        );
        assert!(
            secrets.agent_secret_revision_lookups()[fetches_before..].is_empty(),
            "{case:?}: live constructors use the exact-current cache"
        );
    } else {
        // A recovery constructs streams that refuse operations, and authorizes nothing.
        assert_eq!(observations.len(), 3, "{case:?}");
        assert!(
            observations[1].starts_with("read: Err(") && observations[1].contains("InvalidRequest"),
            "{observations:?}"
        );
        assert!(
            observations[2].starts_with("append: Err(")
                && observations[2].contains("InvalidRequest"),
            "{observations:?}"
        );
        assert_eq!(
            secrets.environment_owner_calls(),
            owners_before + usize::from(!replaying_suffix),
            "only a live snapshot-only load admits the config handle; recovery constructors never look up ownership"
        );
        assert_eq!(
            secrets.agent_secret_revision_lookups().len(),
            fetches_before,
            "{case:?}"
        );
    }
    // No load sends a request.
    assert!(server.peer.read_authorization.lock().unwrap().is_empty());
    assert!(server.peer.append_authorization.lock().unwrap().is_empty());
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_load_stream_constructors_authorize_only_in_live_manual_updates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for case in [
        SnapshotLoadCase {
            manual_update: false,
            deny: false,
            replaying_suffix: true,
        },
        SnapshotLoadCase {
            manual_update: false,
            deny: false,
            replaying_suffix: false,
        },
        SnapshotLoadCase {
            manual_update: true,
            deny: false,
            replaying_suffix: false,
        },
        SnapshotLoadCase {
            manual_update: true,
            deny: true,
            replaying_suffix: false,
        },
    ] {
        snapshot_load_case(deps, last_unique_id, fixture, case).await?;
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn in_flight_authenticated_append_retains_revision_after_rotation_and_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(true).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let mut secret = bearer_secret(
        context.default_environment_id,
        "old-stream-credential",
        &server.url,
    )?;
    secrets.set_agent_secret(secret.clone());
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(secrets.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "rotation-repair");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    let input = data_value!(server.url.clone());
    executor
        .invoke_agent_with_key(&component, &agent, &key, "append", input.clone())
        .await?;
    server.peer.accepted.notified().await;
    executor.commit_oplog(&worker.agent_id).await?;
    rotate(&mut secret, "new-stream-credential")?;
    secrets.set_agent_secret(secret);
    let before_restart = secrets.agent_secret_revision_lookups().len();
    // The held append is released only after the executor is gone, so the restart repairs it.
    drop(executor);
    server.peer.release.notify_one();
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let repaired = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "append", input.clone())
        .await?
        .into_typed::<Result<Option<String>, String>>()?;
    let repair_lookups = secrets.agent_secret_revision_lookups()[before_restart..].to_vec();
    let fresh = executor
        .invoke_and_await_agent(&component, &agent, "append", input)
        .await?
        .into_typed::<Result<Option<String>, String>>()?;

    // The repair fetches the revision that the in-flight append recorded, not the current one.
    assert!(repaired.is_ok(), "{repaired:?}");
    assert_eq!(
        repair_lookups,
        &[(
            AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
            AgentSecretReadMode::Live
        ),],
        "repair must not select the current revision"
    );

    // The repair resends the old credential, the fresh append sends the new one, and the
    // server deduplicates the repaired append.
    assert!(fresh.is_ok(), "{fresh:?}");
    assert_eq!(
        *server.peer.append_authorization.lock().unwrap(),
        vec![
            "Bearer old-stream-credential",
            "Bearer old-stream-credential",
            "Bearer new-stream-credential",
        ]
    );
    assert_eq!(
        server.peer.effects.lock().unwrap().len(),
        2,
        "the repaired append must be deduplicated"
    );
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

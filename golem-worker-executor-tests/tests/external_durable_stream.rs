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
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::card::parse_polymorphic_permission;
use golem_common::model::oplog::host_functions::{
    HostFunctionName, host_request_from_typed_schema_value,
};
use golem_common::model::oplog::payload::{
    HostRequestDurableStreamAppend, HostRequestDurableStreamWriterNew,
};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentEvent, IdempotencyKey};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start, start_with_overrides,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("external_durable_streams")]
    PrecompiledComponent
);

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

struct Peer {
    reads: AtomicUsize,
    authenticated_requests: AtomicUsize,
    read_authorization: Mutex<Vec<String>>,
    append_authorization: Mutex<Vec<String>>,
    attempts: Mutex<Vec<AppendAttempt>>,
    effects: Mutex<Vec<AppendAttempt>>,
    hold_first_append: bool,
    accepted: Notify,
    release: Notify,
}

struct Server {
    peer: Arc<Peer>,
    url: String,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.peer.release.notify_waiters();
        self.task.abort();
    }
}

impl Server {
    async fn start(hold_first_append: bool) -> anyhow::Result<Self> {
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/stream", listener.local_addr()?);
        let router = Router::new()
            .route("/stream", get(read).post(append))
            .with_state(peer.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Ok(Self { peer, url, task })
    }
}

async fn read(
    State(peer): State<Arc<Peer>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let first = peer.reads.fetch_add(1, Ordering::SeqCst) == 0;
    peer.read_authorization.lock().unwrap().push(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string(),
    );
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
    peer.append_authorization.lock().unwrap().push(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string(),
    );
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

#[test]
#[timeout("120s")]
async fn completed_read_replays_without_http_and_preserves_json_lexemes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("ExternalDurableStreams", "read-replay");
    executor.start_agent(&component.id, agent.clone()).await?;
    let expected = vec![
        "[7,3]".to_string(),
        "9007199254740993".to_string(),
        r#"{"a":false}"#.to_string(),
    ];
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "consume_json",
            data_value!(server.url.clone(), "-1", "catch-up", 10u32),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(result, Ok(expected.clone()));
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 1);
    drop(executor);
    let executor = start(deps, &context).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "consume_json",
            data_value!(server.url.clone(), "-1", "catch-up", 10u32),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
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
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller = agent_key!("ExternalDurableStreams", "forward-caller");
    let source = agent_key!("ExternalDurableStreams", "forward-source");
    executor.start_agent(&component.id, caller.clone()).await?;
    executor.start_agent(&component.id, source.clone()).await?;
    let json = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "consume_forwarded_json",
            data_value!("forward-source", format!("{}?strings=true", server.url)),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(
        json,
        Ok(vec!["alpha".into(), "βeta".into(), "gamma".into()])
    );
    let bytes = executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "consume_forwarded_bytes",
            data_value!("forward-source", format!("{}?bytes=true", server.url)),
        )
        .await?
        .into_typed::<Result<Vec<u8>, String>>()?;
    assert_eq!(bytes, Ok(vec![0, 255, 17, 128, 3]));
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 2);
    drop(executor);
    let executor = start(deps, &context).await?;
    // Reconstruct both sides independently; only these two fresh reads may hit HTTP.
    for agent in [&caller, &source] {
        let result = executor
            .invoke_and_await_agent(
                &component,
                agent,
                "consume_json",
                data_value!(server.url.clone(), "now", "catch-up", 1u32),
            )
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
    let server = Server::start(true).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("ExternalDurableStreams", "append-crash");
    let id = executor.start_agent(&component.id, agent.clone()).await?;
    let pending = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let url = server.url.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "append_json",
                    data_value!(
                        url,
                        "stable-writer",
                        vec!["[7,3]".to_string(), "9007199254740993".to_string()],
                        true
                    ),
                )
                .await
        })
    };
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
    let mut appends = Vec::new();
    for entry in &history {
        if let PublicOplogEntry::Start(start) = &entry.entry {
            match start.function_name.as_str() {
                "golem::agent::durable-streams::durable-stream-writer::new" => {
                    let request = host_request_from_typed_schema_value(
                        &start.function_name,
                        start.request.clone().expect("constructor descriptor"),
                    )
                    .map_err(anyhow::Error::msg)?;
                    constructors.push(
                        HostRequestDurableStreamWriterNew::try_from(request)
                            .map_err(anyhow::Error::msg)?,
                    );
                }
                "golem::agent::durable-streams::durable-stream-writer::append" => {
                    let request = host_request_from_typed_schema_value(
                        &start.function_name,
                        start.request.clone().expect("compact append request"),
                    )
                    .map_err(anyhow::Error::msg)?;
                    appends.push(
                        HostRequestDurableStreamAppend::try_from(request)
                            .map_err(anyhow::Error::msg)?,
                    );
                }
                _ => {}
            }
        }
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
    drop(executor);
    let executor = start(deps, &context).await?;
    // Force reconstruction with a read; no POST from either completed append may repeat.
    executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "consume_json",
            data_value!(server.url.clone(), "now", "catch-up", 1u32),
        )
        .await?;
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
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("ExternalDurableStreams", "fork-reader");
    let id = executor.start_agent(&component.id, agent.clone()).await?;
    let key = IdempotencyKey::fresh();
    let parameters = data_value!(server.url.clone(), "-1", "catch-up", 10u32, 25u64);
    let expected = vec![
        "[7,3]".to_string(),
        "9007199254740993".to_string(),
        r#"{"a":false}"#.to_string(),
    ];
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent,
                &key,
                "consume_json_delayed",
                parameters.clone()
            )
            .await?
            .into_typed::<Result<Vec<String>, String>>()?,
        Ok(expected.clone())
    );
    let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    let constructor_start = history
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name
                    == "golem::agent::durable-streams::durable-stream-reader::new" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("reader constructor Start");
    let constructor_end = history
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == constructor_start => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("reader constructor End");
    let start_index = history
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name
                    == "golem::agent::durable-streams::durable-stream-reader::read" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("external read Start");
    let end_index = history
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == start_index => Some(entry.oplog_index),
            _ => None,
        })
        .expect("external read End");
    let buffered_cut = history
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if entry.oplog_index > end_index && start.function_name.contains("wait-for") =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("durable timer after first buffered item");
    for (cut, additional_reads) in [
        (constructor_start, 1),
        (constructor_end, 1),
        (start_index, 1),
        (end_index, 0),
        (buffered_cut, 0),
    ] {
        let before = server.peer.reads.load(Ordering::SeqCst);
        let fork = executor.fork_worker(&id, cut).await?;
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

#[test]
#[timeout("120s")]
async fn concurrent_reads_keep_request_identity_in_both_completion_orders(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for hold_a in [true, false] {
        let server = Server::start(false).await?;
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let agent = agent_key!("ExternalDurableStreams", "concurrent-reads");
        let id = executor.start_agent(&component.id, agent.clone()).await?;
        let pending = {
            let executor = executor.clone();
            let component = component.clone();
            let agent = agent.clone();
            let url_a = format!("{}?label=a&hold={hold_a}", server.url);
            let url_b = format!("{}?label=b&hold={}", server.url, !hold_a);
            tokio::spawn(async move {
                executor
                    .invoke_and_await_agent(
                        &component,
                        &agent,
                        "concurrent_reads",
                        data_value!(url_a, url_b),
                    )
                    .await
            })
        };
        server.peer.accepted.notified().await;
        // Release the slower response only after the other completion reached the guest.
        loop {
            executor.commit_oplog(&id.agent_id).await?;
            let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
            let read_starts: Vec<_> = history
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name
                            == "golem::agent::durable-streams::durable-stream-reader::read" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .collect();
            if history.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::CompletionDelivered(delivery) => {
                    read_starts.contains(&delivery.start_index)
                }
                _ => false,
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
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
        drop(executor);
        let executor = start(deps, &context).await?;
        executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "consume_json",
                data_value!(server.url.clone(), "now", "catch-up", 1u32),
            )
            .await?;
        assert_eq!(
            server.peer.reads.load(Ordering::SeqCst),
            3,
            "completed concurrent replay must not reconnect either reader"
        );
    }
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
    let server = Server::start(true).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("ExternalDurableStreams", "cancel-append");
    executor.start_agent(&component.id, agent.clone()).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "cancelled_append",
            data_value!(server.url.clone(), "cancel-writer", 500u64),
        )
        .await?
        .into_typed::<Result<Vec<Option<String>>, String>>()?;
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
    secrets.set_agent_secret(AgentSecret {
        id: AgentSecretId::new(),
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["bearer".into()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("test-ds-secret".into())),
    });
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(secrets.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("AuthenticatedDurableStreams", "auth");
    let id = executor.start_agent(&component.id, agent.clone()).await?;
    for method in ["read", "append"] {
        let result = executor
            .invoke_and_await_agent(&component, &agent, method, data_value!(server.url.clone()))
            .await?;
        if method == "read" {
            assert_eq!(
                result.into_typed::<Result<Vec<String>, String>>()?,
                Ok(vec![
                    "[7,3]".into(),
                    "9007199254740993".into(),
                    r#"{"a":false}"#.into()
                ])
            );
        } else {
            assert_eq!(
                result.into_typed::<Result<Option<String>, String>>()?,
                Ok(Some("receipt-1".into()))
            );
        }
    }
    assert_eq!(secrets.agent_secret_revision_calls(), 4);
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 2);
    let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert!(!serde_json::to_string(&history)?.contains("test-ds-secret"));
    let owners_before_restart = secrets.environment_owner_calls();
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "read", data_value!(server.url.clone()))
        .await?;
    assert_eq!(
        secrets.agent_secret_revision_calls(),
        6,
        "only the fresh constructor selection and read may fetch a secret"
    );
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 3);
    assert_eq!(server.peer.attempts.lock().unwrap().len(), 1);
    assert_eq!(
        secrets.environment_owner_calls(),
        owners_before_restart + 2,
        "only the fresh constructor and read may resolve current ownership"
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn foreign_stream_auth_uses_current_owner_and_replays_without_lookups(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::card::parse_polymorphic_permission;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::schema::{NamedFieldType, SecretValuePayload, TypedSchemaValue};

    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let secrets = Arc::new(TestEnvironmentStateService::default());
    let foreign = EnvironmentId::new();
    let secret_id = AgentSecretId::new();
    secrets.set_agent_secret(AgentSecret {
        id: secret_id,
        owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: foreign,
        path: CanonicalAgentSecretPath(vec!["bearer".into()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("test-ds-secret".into())),
    });
    let owner = |application: &str| EnvironmentOwnerPattern::Environment {
        account: "test@golem".into(),
        application: application.try_into().unwrap(),
        environment: "foreign-env".try_into().unwrap(),
    };
    secrets.set_environment_owner(foreign, owner("foreign-app"));
    let overrides = TestExecutorOverrides {
        environment_state_service: Some(secrets.clone()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .update_agent_provision_config("ExternalDurableStreams", |config| {
            for grant in [
                "secret(test@golem/foreign-app/foreign-env) @ * : hold : bearer",
                "secret(test@golem/renamed-app/foreign-env) @ * : hold : bearer",
                "secret(test@golem/foreign-app/foreign-env) @ * : reveal : bearer",
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(grant).unwrap());
            }
            for target in ["test-app/test-env", "renamed-app/foreign-env"] {
                config.initial_permissions.lower_bound.negative.push(
                    format!("secret(test@golem/{target}) @ * : reveal : bearer")
                        .parse()
                        .unwrap(),
                );
            }
        })
        .store()
        .await?;
    let agent = agent_key!("ExternalDurableStreams", "foreign-auth");
    let input = || {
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
                    SchemaValue::String(server.url.clone()),
                    SchemaValue::Secret(SecretValuePayload {
                        secret_id: secret_id.0,
                        environment_id: foreign.0.into(),
                        owner: golem_common::schema::schema_value::SecretOwner::Environment,
                        config_key: Some(vec!["bearer".into()]),
                        resolved_at: jiff::Timestamp::UNIX_EPOCH,
                        category: None,
                    }),
                ],
            },
        )
    };
    let output = executor
        .invoke_and_await_agent(&component, &agent, "consume_authenticated_json", input())
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(
        output,
        Ok(vec![
            "[7,3]".into(),
            "9007199254740993".into(),
            r#"{"a":false}"#.into()
        ])
    );
    assert_eq!(secrets.agent_secret_revision_calls(), 2);
    secrets.set_environment_owner(foreign, owner("renamed-app"));
    let denied = executor
        .invoke_and_await_agent(&component, &agent, "consume_authenticated_json", input())
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(
        denied,
        Err("DurableStreamErrorKind::PermissionDenied: Durable stream access denied".into())
    );
    assert_eq!(
        secrets.agent_secret_revision_calls(),
        2,
        "deny before material fetch"
    );
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 1);
    let owners_before_restart = secrets.environment_owner_calls();
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let replay = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "consume_json",
            data_value!(server.url.clone(), "0", "catch-up", 0u32),
        )
        .await?
        .into_typed::<Result<Vec<String>, String>>()?;
    assert_eq!(replay, Ok(vec![]));
    assert_eq!(secrets.environment_owner_calls(), owners_before_restart);
    assert_eq!(secrets.agent_secret_revision_calls(), 2);
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 1);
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
        let server = Server::start(false).await?;
        let context = TestContext::new(last_unique_id);
        let secrets = Arc::new(TestEnvironmentStateService::default());
        let mut secret = AgentSecret {
            id: AgentSecretId::new(),
            owner: golem_common::model::agent_secret::AgentSecretOwner::Environment,
            destinations: vec![],
            environment_id: context.default_environment_id,
            path: CanonicalAgentSecretPath(vec!["bearer".into()]),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String("snapshot-old-credential".into())),
        };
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
        let initial =
            crate::hot_update::wait_for_snapshot_after(&executor, &worker, OplogIndex::INITIAL)
                .await?;
        let url = format!("{}?hold_once=true&load_writer=true", server.url);
        executor
            .invoke_and_await_agent(&component, &agent, "open_reader", data_value!(url.clone()))
            .await?;
        let snapshot =
            crate::hot_update::wait_for_snapshot_after(&executor, &worker, initial).await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(&component, &agent, &key, "read_open_reader", data_value!())
            .await?;
        server.peer.accepted.notified().await;
        executor.commit_oplog(&worker.agent_id).await?;
        secret.revision = secret.revision.next()?;
        secret.secret_value = Some(SchemaValue::String("snapshot-new-credential".into()));
        if replace_identity {
            secret.id = AgentSecretId::new();
        }
        secrets.set_agent_secret(secret.clone());
        let before_restart = secrets.agent_secret_revision_lookups().len();
        drop(executor);
        server.peer.release.notify_one();
        let mut recovery_overrides = overrides;
        recovery_overrides.configure = Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        }));
        let executor = start_with_overrides(deps, &context, recovery_overrides.clone()).await?;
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
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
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
            })
            .await?;
        }
        let repaired = repaired?.into_typed::<Result<Vec<String>, String>>()?;
        assert_eq!(
            repaired,
            Ok(vec![
                "[7,3]".into(),
                "9007199254740993".into(),
                r#"{"a":false}"#.into()
            ])
        );
        assert_eq!(
            &secrets.agent_secret_revision_lookups()[before_restart..],
            &[(
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                AgentSecretReadMode::Historical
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
        if !replace_identity {
            secrets.remove_environment_owner(context.default_environment_id);
            let denied = executor
                .invoke_and_await_agent(&component, &agent, "read_open_reader", data_value!())
                .await?
                .into_typed::<Result<Vec<String>, String>>()?;
            assert_eq!(
                denied,
                Err(
                    "DurableStreamErrorKind::PermissionDenied: Durable stream access denied".into()
                )
            );
            assert_eq!(
                secrets.agent_secret_revision_lookups().len(),
                before_restart + 1
            );
            assert_eq!(server.peer.read_authorization.lock().unwrap().len(), 2);

            secrets.set_agent_secret(secret.clone());
            let before_selection = executor
                .get_oplog(&worker, OplogIndex::INITIAL)
                .await?
                .last()
                .expect("the completed read has an oplog")
                .oplog_index;
            let owners_before = secrets.environment_owner_calls();
            secrets.fail_next_environment_owner_lookups(1);
            let fresh_key = IdempotencyKey::fresh();
            let fresh = executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &fresh_key,
                    "read_open_reader",
                    data_value!(),
                )
                .await?
                .into_typed::<Result<Vec<String>, String>>()?;
            assert!(fresh.is_ok(), "{fresh:?}");
            assert!(secrets.environment_owner_calls() >= owners_before + 2);
            let suffix: Vec<_> = executor
                .get_oplog(&worker, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .filter(|entry| entry.oplog_index > before_selection)
                .collect();
            let starts: Vec<_> = suffix
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name
                            == HostFunctionName::GolemAgentDurableStreamReaderRead.to_string() =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(starts.len(), 1, "selection failure writes no Start");
            let retry_error = suffix
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Error(_) => Some(entry.oplog_index),
                    _ => None,
                })
                .expect("the injected owner-lookup outage must record a retry error");
            assert!(
                retry_error < starts[0],
                "the outage must occur during selection, before Start, not during send authorization"
            );
            assert_eq!(
                &secrets.agent_secret_revision_lookups()[before_restart + 1..],
                &[
                    (
                        AgentSecretRevisionSelector::Current,
                        AgentSecretReadMode::Live
                    ),
                    (
                        AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL.next()?),
                        AgentSecretReadMode::Historical
                    ),
                ],
                "a refused deferred selection must allow a later authorized selection"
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

            secret.revision = secret.revision.next()?;
            secret.secret_value = Some(SchemaValue::String("snapshot-later-credential".into()));
            secrets.set_agent_secret(secret);
            let owners_before = secrets.environment_owner_calls();
            let fetches_before = secrets.agent_secret_revision_calls();
            let sends_before = server.peer.read_authorization.lock().unwrap().len();
            executor.commit_oplog(&worker.agent_id).await?;
            drop(executor);
            let executor = start_with_overrides(deps, &context, recovery_overrides).await?;
            let restored = executor
                .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
                .await?
                .into_typed::<Option<String>>()?;
            assert_eq!(restored, Some(url));
            let load_observations = executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "snapshot_load_observations",
                    data_value!(),
                )
                .await?
                .into_typed::<Vec<String>>()?;
            assert_eq!(load_observations, vec!["reader and writer constructed"]);
            assert_eq!(secrets.environment_owner_calls(), owners_before);
            assert_eq!(secrets.agent_secret_revision_calls(), fetches_before);
            assert_eq!(
                server.peer.read_authorization.lock().unwrap().len(),
                sends_before
            );
        }
    }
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
    for (manual_update, deny, replaying_suffix) in [
        (false, false, true),
        (false, false, false),
        (true, false, false),
        (true, true, false),
    ] {
        let server = Server::start(false).await?;
        let context = TestContext::new(last_unique_id);
        let secrets = Arc::new(TestEnvironmentStateService::default());
        secrets.set_agent_secret(AgentSecret {
            id: AgentSecretId::new(),
            owner: AgentSecretOwner::Environment,
            destinations: vec![],
            environment_id: context.default_environment_id,
            path: CanonicalAgentSecretPath(vec!["bearer".into()]),
            revision: AgentSecretRevision::INITIAL,
            secret_type: SchemaGraph::anonymous(SchemaType::string()),
            secret_value: Some(SchemaValue::String("snapshot-load-credential".into())),
        });
        let overrides = TestExecutorOverrides {
            environment_state_service: Some(secrets.clone()),
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation {
                    count: if replaying_suffix { 2 } else { 1 },
                };
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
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
            crate::hot_update::wait_for_snapshot_after(&executor, &worker, OplogIndex::INITIAL)
                .await?
        };
        let url = format!(
            "{}?load_writer=true&load_operations={}",
            server.url, !manual_update
        );
        executor
            .invoke_and_await_agent(&component, &agent, "open_reader", data_value!(url))
            .await?;
        let snapshot =
            crate::hot_update::wait_for_snapshot_after(&executor, &worker, initial).await?;
        if replaying_suffix {
            executor
                .invoke_and_await_agent(&component, &agent, "open_reader_url", data_value!())
                .await?;
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert!(history.iter().any(|entry| {
                entry.oplog_index > snapshot
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            }));
            assert!(history.iter().all(|entry| {
                entry.oplog_index <= snapshot
                    || !matches!(entry.entry, PublicOplogEntry::Snapshot(_))
            }));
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
                .wait_for_component_revision(
                    &worker,
                    target.revision,
                    std::time::Duration::from_secs(30),
                )
                .await?;
            executor
        } else {
            drop(executor);
            start_with_overrides(deps, &context, overrides).await?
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
        assert_eq!(
            observations.first().map(String::as_str),
            Some("reader and writer constructed")
        );
        if manual_update {
            assert_eq!(observations.len(), 1);
            assert_eq!(
                secrets.environment_owner_calls(),
                owners_before + 3,
                "live load admits the config handle, then checks both constructors"
            );
            let expected = if deny {
                vec![]
            } else {
                vec![
                    (
                        AgentSecretRevisionSelector::Current,
                        AgentSecretReadMode::Live
                    );
                    2
                ]
            };
            assert_eq!(
                &secrets.agent_secret_revision_lookups()[fetches_before..],
                &expected
            );
        } else {
            assert_eq!(observations.len(), 3);
            assert!(
                observations[1].starts_with("read: Err(")
                    && observations[1].contains("InvalidRequest"),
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
                fetches_before
            );
        }
        assert!(server.peer.read_authorization.lock().unwrap().is_empty());
        assert!(server.peer.append_authorization.lock().unwrap().is_empty());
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
    let mut secret = AgentSecret {
        id: AgentSecretId::new(),
        owner: AgentSecretOwner::Environment,
        destinations: vec![],
        environment_id: context.default_environment_id,
        path: CanonicalAgentSecretPath(vec!["bearer".into()]),
        revision: AgentSecretRevision::INITIAL,
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: Some(SchemaValue::String("old-stream-credential".into())),
    };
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
    secret.revision = secret.revision.next()?;
    secret.secret_value = Some(SchemaValue::String("new-stream-credential".into()));
    secrets.set_agent_secret(secret);
    let before_restart = secrets.agent_secret_revision_lookups().len();
    drop(executor);
    server.peer.release.notify_one();
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let repaired = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "append", input.clone())
        .await?
        .into_typed::<Result<Option<String>, String>>()?;
    assert!(repaired.is_ok(), "{repaired:?}");
    assert_eq!(
        &secrets.agent_secret_revision_lookups()[before_restart..],
        &[(
            AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
            AgentSecretReadMode::Historical
        ),],
        "repair must not select the current revision"
    );
    let fresh = executor
        .invoke_and_await_agent(&component, &agent, "append", input)
        .await?
        .into_typed::<Result<Option<String>, String>>()?;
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

#[test]
#[timeout("120s")]
async fn concurrent_appends_keep_identity_in_both_completion_orders(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for hold_a in [true, false] {
        let server = Server::start(false).await?;
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let agent = agent_key!("ExternalDurableStreams", "concurrent-appends");
        let id = executor.start_agent(&component.id, agent.clone()).await?;
        let pending = {
            let executor = executor.clone();
            let component = component.clone();
            let agent = agent.clone();
            let url_a = format!("{}?hold={hold_a}", server.url);
            let url_b = format!("{}?hold={}", server.url, !hold_a);
            tokio::spawn(async move {
                executor
                    .invoke_and_await_agent(
                        &component,
                        &agent,
                        "concurrent_appends",
                        data_value!(url_a, url_b, "writer-a", "writer-b"),
                    )
                    .await
            })
        };
        server.peer.accepted.notified().await;
        loop {
            executor.commit_oplog(&id.agent_id).await?;
            let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
            let starts: Vec<_> = history
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name
                            == "golem::agent::durable-streams::durable-stream-writer::append" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .collect();
            if history.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::CompletionDelivered(delivery) => {
                    starts.contains(&delivery.start_index)
                }
                _ => false,
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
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
        drop(executor);
        let executor = start(deps, &context).await?;
        executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "consume_json",
                data_value!(server.url.clone(), "now", "catch-up", 1u32),
            )
            .await?;
        assert_eq!(
            server.peer.attempts.lock().unwrap().len(),
            2,
            "completed append replay must not POST"
        );
    }
    Ok(())
}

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
    AgentSecretId, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::oplog::host_functions::host_request_from_typed_schema_value;
use golem_common::model::oplog::payload::{
    HostRequestDurableStreamAppend, HostRequestDurableStreamWriterNew,
};
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentStatus, IdempotencyKey, OwnedAgentId};
use golem_common::schema::{FromSchema, SchemaGraph, SchemaType, SchemaValue};
use golem_common::{agent_id, data_value};
use golem_service_base::model::agent_secret::AgentSecret;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::active_agents::memory_probe::{MemoryProbe, MemorySnapshot};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    FixedInvocationLimitResourceLimits, LastUniqueId, PrecompiledComponent, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, start,
    start_with_overrides,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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
    let agent = agent_id!("ExternalDurableStreams", "read-replay");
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
    let caller = agent_id!("ExternalDurableStreams", "forward-caller");
    let source = agent_id!("ExternalDurableStreams", "forward-source");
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
    let agent = agent_id!("ExternalDurableStreams", "append-crash");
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
    executor.commit_oplog(&id).await?;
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
    let agent = agent_id!("ExternalDurableStreams", "fork-reader");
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
        let fork = golem_common::phantom_agent_id!(
            "ExternalDurableStreams",
            uuid::Uuid::new_v4(),
            "fork-reader"
        );
        executor.fork_worker(&id, &fork.to_string(), cut).await?;
        let result = executor
            .invoke_and_await_agent_with_key(
                &component,
                &fork,
                &key,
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
        let agent = agent_id!("ExternalDurableStreams", "concurrent-reads");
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
            executor.commit_oplog(&id).await?;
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
    let agent = agent_id!("ExternalDurableStreams", "cancel-append");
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
    let agent = agent_id!("AuthenticatedDurableStreams", "auth");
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
    assert_eq!(secrets.agent_secret_revision_calls(), 2);
    assert_eq!(server.peer.authenticated_requests.load(Ordering::SeqCst), 2);
    let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert!(!serde_json::to_string(&history)?.contains("test-ds-secret"));
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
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
        let agent = agent_id!("ExternalDurableStreams", "concurrent-appends");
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
            executor.commit_oplog(&id).await?;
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

/// Bounds the wait for an idle victim to settle and for admission to evict it. It bounds a
/// failure; it does not order the steps.
const EVICTION_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long each stalled memory reading blocks; longer than `SHORT_ATTEMPT_MS`, so an admission
/// that reads it finishes after the attempt deadline.
const LATE_SNAPSHOT: Duration = Duration::from_millis(100);

/// The timeout of an attempt that is expected to expire during admission.
const SHORT_ATTEMPT_MS: u64 = 30;

/// The failure class `consume_json_once` returns.
#[derive(Debug, PartialEq, FromSchema)]
enum ReadFailure {
    Timeout,
    Other { details: String },
}

/// Memory usage that admission reads, controlled by the test. Under pressure the probe reports
/// the whole limit. After `release_after`, it reports no usage once the delay passes, as a
/// process RSS shows freed memory only some time after an evicted worker stops. While stalled,
/// every snapshot blocks its caller, as a slow synchronous read of the memory state does. Every
/// snapshot stalls, not only the next one, because another admission of the executor, such as
/// the start of an agent, can read the probe before the admission under test.
#[derive(Debug, Default)]
struct LaggingUsage {
    pressure: Mutex<Option<Option<Instant>>>,
    stall: Mutex<Option<Duration>>,
}

impl LaggingUsage {
    fn stall_snapshots(&self, stall: Duration) {
        *self.stall.lock().unwrap() = Some(stall);
    }

    fn stop_stalling(&self) {
        *self.stall.lock().unwrap() = None;
    }

    fn press(&self) {
        *self.pressure.lock().unwrap() = Some(None);
    }

    fn release_after(&self, delay: Duration) {
        *self.pressure.lock().unwrap() = Some(Some(Instant::now() + delay));
    }

    fn relieve(&self) {
        *self.pressure.lock().unwrap() = None;
    }
}

#[derive(Debug)]
struct LaggingProbe {
    limit_bytes: u64,
    usage: Arc<LaggingUsage>,
}

impl MemoryProbe for LaggingProbe {
    fn snapshot(&self) -> MemorySnapshot {
        let stall = *self.usage.stall.lock().unwrap();
        if let Some(stall) = stall {
            std::thread::sleep(stall);
        }
        let pressed = match *self.usage.pressure.lock().unwrap() {
            None => false,
            Some(None) => true,
            Some(Some(release_at)) => Instant::now() < release_at,
        };
        MemorySnapshot {
            limit_bytes: self.limit_bytes,
            current_bytes: if pressed { self.limit_bytes } else { 0 },
        }
    }
}

/// Starts an idle agent that the next admission can evict.
async fn idle_victim(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    name: &str,
    url: &str,
) -> anyhow::Result<OwnedAgentId> {
    let agent = agent_id!("ExternalDurableStreams", name);
    let id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(
            component,
            &agent,
            "consume_json",
            data_value!(url.to_string(), "-1", "catch-up", 0u32),
        )
        .await?;
    executor
        .wait_for_status(&id, AgentStatus::Idle, EVICTION_SETTLE_TIMEOUT)
        .await?;
    let owned = OwnedAgentId::new(component.environment_id, &id);
    assert!(executor.worker_is_loaded(&owned).await);
    Ok(owned)
}

/// Reads once under memory pressure. Admission evicts `victim`, and the probe shows the freed
/// memory 100 ms after the eviction.
async fn read_under_pressure(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent: &golem_common::model::agent::ParsedAgentId,
    usage: &LaggingUsage,
    victim: &OwnedAgentId,
    url: &str,
    timeout_ms: u64,
) -> anyhow::Result<Result<Vec<String>, ReadFailure>> {
    usage.press();
    let observe_eviction = async {
        tokio::time::timeout(EVICTION_SETTLE_TIMEOUT, async {
            while executor.worker_is_loaded(victim).await {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("admission did not evict the idle victim");
        usage.release_after(Duration::from_millis(100));
    };
    let read = async {
        executor
            .invoke_and_await_agent(
                component,
                agent,
                "consume_json_once",
                data_value!(url.to_string(), timeout_ms),
            )
            .await?
            .into_typed::<Result<Vec<String>, ReadFailure>>()
    };
    let ((), result) = tokio::join!(observe_eviction, read);
    usage.relieve();
    result
}

#[test]
#[timeout("120s")]
async fn admission_wait_counts_against_the_attempt_deadline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let usage = Arc::new(LaggingUsage::default());
    let probe_usage = usage.clone();
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.memory.system_memory_override = Some(64 * 1024 * 1024 * 1024);
        })),
        create_memory_probe: Some(Arc::new(move |limit_bytes| {
            Box::new(LaggingProbe {
                limit_bytes,
                usage: probe_usage.clone(),
            }) as Box<dyn MemoryProbe>
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_id!("ExternalDurableStreams", "admission-deadline");
    executor.start_agent(&component.id, agent.clone()).await?;
    let expected = vec![
        "[7,3]".to_string(),
        "9007199254740993".to_string(),
        r#"{"a":false}"#.to_string(),
    ];

    // With enough budget, the read waits in the post-eviction window and then sends its request.
    let victim = idle_victim(&executor, &component, "victim-a", &server.url).await?;
    let result = read_under_pressure(
        &executor,
        &component,
        &agent,
        &usage,
        &victim,
        &server.url,
        10_000,
    )
    .await?;
    assert_eq!(result, Ok(expected));
    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 1);

    // A 30 ms attempt expires while admission waits for the freed memory, so it times out
    // without a request, and with SDK retries off no later attempt sends one either.
    let victim = idle_victim(&executor, &component, "victim-b", &server.url).await?;
    let result = read_under_pressure(
        &executor,
        &component,
        &agent,
        &usage,
        &victim,
        &server.url,
        30,
    )
    .await?;
    assert_eq!(
        result,
        Err(ReadFailure::Timeout),
        "the attempt must expire during admission"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        server.peer.reads.load(Ordering::SeqCst),
        1,
        "an attempt whose deadline passed during admission must not send its request"
    );
    Ok(())
}

/// Overrides that give admission a `LaggingProbe` over `usage`.
fn lagging_probe_overrides(usage: &Arc<LaggingUsage>) -> TestExecutorOverrides {
    let usage = usage.clone();
    TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.memory.system_memory_override = Some(64 * 1024 * 1024 * 1024);
        })),
        create_memory_probe: Some(Arc::new(move |limit_bytes| {
            Box::new(LaggingProbe {
                limit_bytes,
                usage: usage.clone(),
            }) as Box<dyn MemoryProbe>
        })),
        ..Default::default()
    }
}

/// The process-wide count of idle workers that memory admission evicted.
fn idle_evictions() -> f64 {
    prometheus::default_registry()
        .gather()
        .iter()
        .filter(|family| family.name() == "worker_eviction_total")
        .flat_map(|family| family.metric.iter())
        .filter(|metric| {
            metric
                .label
                .iter()
                .any(|label| label.name() == "class" && label.value() == "LoadedIdle")
        })
        .map(|metric| metric.counter.value())
        .sum()
}

async fn read_once(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent: &golem_common::model::agent::ParsedAgentId,
    url: &str,
    timeout_ms: u64,
) -> anyhow::Result<Result<Vec<String>, ReadFailure>> {
    executor
        .invoke_and_await_agent(
            component,
            agent,
            "consume_json_once",
            data_value!(url.to_string(), timeout_ms),
        )
        .await?
        .into_typed::<Result<Vec<String>, ReadFailure>>()
}

#[test]
#[timeout("120s")]
async fn admission_that_finishes_after_the_deadline_times_out_without_charging_quota(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let usage = Arc::new(LaggingUsage::default());
    // No HTTP call is allowed, so an attempt that charges its call traps the invocation.
    let overrides = TestExecutorOverrides {
        resource_limits: Some(Arc::new(FixedInvocationLimitResourceLimits {
            per_invocation_http_call_limit: 0,
            per_invocation_rpc_call_limit: u64::MAX,
        })),
        ..lagging_probe_overrides(&usage)
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_id!("ExternalDurableStreams", "late-admission");
    executor.start_agent(&component.id, agent.clone()).await?;

    // The memory reading blocks past the deadline and then shows room, so admission grants after
    // the deadline. The attempt drops the grant and charges no HTTP call.
    usage.stall_snapshots(LATE_SNAPSHOT);
    assert_eq!(
        read_once(&executor, &component, &agent, &server.url, SHORT_ATTEMPT_MS).await?,
        Err(ReadFailure::Timeout),
        "a grant after the deadline must report the timeout without charging the HTTP call"
    );
    usage.stop_stalling();

    // The memory reading blocks past the deadline and shows no room, and nothing can be evicted,
    // so admission rejects after the deadline. The attempt reports its timeout, not the rejection.
    usage.press();
    usage.stall_snapshots(LATE_SNAPSHOT);
    assert_eq!(
        read_once(&executor, &component, &agent, &server.url, SHORT_ATTEMPT_MS).await?,
        Err(ReadFailure::Timeout),
        "a rejection after the deadline must report the timeout"
    );
    usage.stop_stalling();

    assert_eq!(server.peer.reads.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn cancelled_admission_does_not_cancel_the_victim_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("external_durable_streams")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let server = Server::start(false).await?;
    let context = TestContext::new(last_unique_id);
    let usage = Arc::new(LaggingUsage::default());
    // `paused` holds the victim's status write; `reached` sits below it and counts the writes that
    // the hold let through to storage.
    let paused = KeyValueStorageFaults::default();
    let reached = KeyValueStorageFaults::default();
    let overrides = TestExecutorOverrides {
        // Only lifecycle stops write the status cache, so the held write is the victim's.
        configure: Some(Arc::new(|config| {
            config.memory.system_memory_override = Some(64 * 1024 * 1024 * 1024);
            config.agent_status_flush.interval = Duration::from_secs(3600);
        })),
        wrap_key_value_storage: Some(Arc::new({
            let paused = paused.clone();
            let reached = reached.clone();
            move |inner| {
                Arc::new(FaultInjectingKeyValueStorage::new(
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, reached.clone())),
                    paused.clone(),
                ))
            }
        })),
        ..lagging_probe_overrides(&usage)
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_id!("ExternalDurableStreams", "cancelled-eviction");
    executor.start_agent(&component.id, agent.clone()).await?;
    let victim = idle_victim(&executor, &component, "victim", &server.url).await?;

    // Admission evicts the victim, whose stop holds its lifecycle lock while it writes its status.
    // The attempt deadline passes during that write and cancels the admission.
    let gate = paused.pause_next("update_status");
    usage.press();
    let (result, ()) = tokio::join!(
        read_once(&executor, &component, &agent, &server.url, 2_000),
        async {
            tokio::time::timeout(EVICTION_SETTLE_TIMEOUT, gate.entered())
                .await
                .expect("admission did not stop the victim");
        }
    );
    assert_eq!(result?, Err(ReadFailure::Timeout));
    assert_eq!(
        executor
            .active_entity_metadata(&victim)
            .await
            .map(|metadata| metadata.accepting_entities),
        Some(false),
        "the stop fences the victim's entity admission"
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(500),
            executor.worker_is_loaded(&victim)
        )
        .await
        .is_err(),
        "the cancelled admission must leave the victim's stop running"
    );

    let writes = reached.calls("update_status");
    let evictions = idle_evictions();
    usage.relieve();
    gate.release();
    tokio::time::timeout(EVICTION_SETTLE_TIMEOUT, async {
        while executor.worker_is_loaded(&victim).await {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the victim did not finish unloading");
    assert!(
        reached.calls("update_status") > writes,
        "the stop must finish the status write it started"
    );
    // The counter is process-wide, so other tests can only raise it; the cancelled admission's
    // own eviction must raise it too.
    tokio::time::timeout(EVICTION_SETTLE_TIMEOUT, async {
        while idle_evictions() <= evictions {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the stop that outlived its admission must count the eviction");

    // The next invocation starts the victim again and reopens its entity admission.
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id!("ExternalDurableStreams", "victim"),
            "consume_json",
            data_value!(server.url.clone(), "-1", "catch-up", 0u32),
        )
        .await?;
    assert_eq!(
        executor
            .active_entity_metadata(&victim)
            .await
            .map(|metadata| metadata.accepting_entities),
        Some(true)
    );
    Ok(())
}

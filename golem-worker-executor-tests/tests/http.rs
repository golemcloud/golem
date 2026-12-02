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
use axum::routing::post;
use bytes::Bytes;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentStatus, IdempotencyKey};
use golem_common::schema::SchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, WorkerExecutorTestDependencies, start,
};
use http::HeaderMap;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use test_r::{inherit_test_dep, test};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::spawn;
use tokio::sync::mpsc;
use tokio::time::{Duration, timeout};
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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            let route = Router::new().route(
                "/",
                post(move |headers: HeaderMap, body: Bytes| async move {
                    let header = headers.get("X-Test").unwrap().to_str().unwrap();
                    let body = String::from_utf8(body.to_vec()).unwrap();
                    format!("response is {header} {body}")
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    env.insert("RUST_BACKTRACE".to_string(), "full".to_string());

    let agent_id = agent_key!("HttpClient");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let rx = executor.capture_output(&worker_id).await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    drop(rx);
    http_server.abort();

    assert_eq!(
        result.into_typed::<String>()?,
        "200 response is test-header test-body"
    );
    Ok(())
}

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
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent = agent_key!("HttpClient4");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    for (write_first, cancel) in [(false, false), (true, false), (true, true)] {
        let result = timeout(
            Duration::from_secs(20),
            executor.invoke_and_await_agent(
                &component,
                &agent,
                "consume_unsent_request_body",
                data_value!(write_first, cancel),
            ),
        )
        .await??
        .into_typed::<String>()?;
        assert_eq!(result, "unsent");
    }
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(!oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Start(start)
            if matches!(start.function_name.as_str(),
                "http::types::request::contents-write" | "http::types::request::trailers-write"))));
    drop(executor);
    let executor = start(deps, &context).await?;
    let result = timeout(
        Duration::from_secs(20),
        executor.invoke_and_await_agent(&component, &agent, "stored_send_error", data_value!()),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(result, "none");
    Ok(())
}

#[test]
#[test_r::timeout("2m")]
async fn outgoing_http_retained_request_write_settles_and_replays_across_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::HostRequestP3HttpRequestBodyWrite;
    use golem_common::model::oplog::payload::types::SerializableP3HttpWriteOutcome;
    use golem_common::schema::FromSchema;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let uploads = Arc::new(Mutex::new(Vec::new()));
    let captured = uploads.clone();
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let server = spawn(async move {
        let router = Router::new().route(
            "/deferred",
            post(move |body: Bytes| {
                captured.lock().unwrap().push(body.to_vec());
                async { "accepted" }
            }),
        );
        axum::serve(listener, router).await.unwrap();
    });
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            agent.clone(),
            HashMap::from([("PORT".to_string(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let result = timeout(
        Duration::from_secs(20),
        executor.invoke_and_await_agent(&component, &agent, "retain_unsent_request", data_value!()),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(result, "unsent");
    let idle = executor
        .invoke_and_await_agent(&component, &agent, "stored_send_error", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(idle, "none");
    let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let settled_before_acceptance = before
        .iter()
        .filter_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                .then_some(entry.oplog_index)
        })
        .max()
        .expect("the invocations must settle while the native consumer is absent");
    assert!(!before.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Start(start)
            if start.function_name == "http::types::request::contents-write")));
    assert!(uploads.lock().unwrap().is_empty());
    let status = executor
        .invoke_and_await_agent(&component, &agent, "send_retained_request", data_value!())
        .await?
        .into_typed::<u16>()?;
    assert_eq!(status, 200);
    let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let writes: Vec<_> = after
        .iter()
        .filter(|entry| {
            matches!(&entry.entry,
            PublicOplogEntry::Start(start)
                if start.function_name == "http::types::request::contents-write")
        })
        .collect();
    assert!(!writes.is_empty());
    let PublicOplogEntry::Start(first_write) = &writes[0].entry else {
        unreachable!()
    };
    let cancelled = HostRequestP3HttpRequestBodyWrite::from_value(
        first_write.request.as_ref().unwrap().value(),
    )?;
    assert_eq!(cancelled.sequence, 0);
    assert_eq!(cancelled.offered, 8);
    assert!(matches!(
        cancelled.outcome,
        SerializableP3HttpWriteOutcome::Cancelled(0) | SerializableP3HttpWriteOutcome::Completed(8)
    ));
    assert!(
        writes
            .iter()
            .all(|entry| entry.oplog_index > settled_before_acceptance)
    );
    let write_ends: Vec<_> = after
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(end)
                if writes.iter().any(|start| start.oplog_index == end.start_index))
        })
        .collect();
    assert_eq!(write_ends.len(), writes.len());
    assert_eq!(*uploads.lock().unwrap(), vec![b"deferred".to_vec()]);

    drop(executor);
    let executor = start(deps, &context).await?;
    let result = timeout(
        Duration::from_secs(20),
        executor.invoke_and_await_agent(&component, &agent, "stored_send_error", data_value!()),
    )
    .await
    .expect("replay must finish the retained writer before starting a fresh invocation")?
    .into_typed::<String>()?;
    assert_eq!(result, "none");
    let replayed = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let replayed_writes: Vec<_> = replayed
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "http::types::request::contents-write")
        })
        .collect();
    assert_eq!(replayed_writes, writes);
    let replayed_write_ends: Vec<_> = replayed
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(end)
                if writes.iter().any(|start| start.oplog_index == end.start_index))
        })
        .collect();
    assert_eq!(replayed_write_ends, write_ends);
    assert_eq!(*uploads.lock().unwrap(), vec![b"deferred".to_vec()]);
    server.abort();
    Ok(())
}

#[test]
#[test_r::timeout("4m")]
async fn outgoing_http_queued_cancel_and_pending_contents_replay_without_duplicate_uploads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::payload::types::SerializableP3HttpWriteOutcome;
    use golem_common::model::oplog::{HostRequestP3HttpRequestBodyWrite, OplogEntry};
    use golem_common::schema::FromSchema;
    use golem_worker_executor_test_utils::ReplayAdmissionStage;

    for scenario in [1u8, 2] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let uploads = Arc::new(Mutex::new(Vec::new()));
        let captured = uploads.clone();
        let (checkpoints, mut arrived) = mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
        let port = listener.local_addr()?.port();
        let server = spawn(async move {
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
                    axum::routing::get(move || {
                        let (release, wait) = tokio::sync::oneshot::channel();
                        checkpoints.send(release).unwrap();
                        async move {
                            wait.await.unwrap();
                            "released"
                        }
                    }),
                );
            axum::serve(listener, router).await.unwrap();
        });
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let agent = agent_key!("HttpClient4");
        let worker = executor
            .start_agent_with(
                &component.id,
                agent.clone(),
                HashMap::from([("PORT".to_string(), port.to_string())]),
                Vec::new(),
            )
            .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent, "retain_unsent_request", data_value!())
                .await?
                .into_typed::<String>()?,
            "unsent"
        );
        let mut acceptance = (scenario == 2).then(|| {
            executor.gate_next_replay_access_admission(
                &worker.agent_id,
                "http::types::request::contents-write",
                ReplayAdmissionStage::BeforeLiveStart,
            )
        });
        let ready = executor.signal_next_http_contents_write_ready(&worker.agent_id);
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &key,
                "send_intercepted_request",
                data_value!(scenario),
            )
            .await?;
        if scenario == 1 {
            let release = timeout(Duration::from_secs(20), arrived.recv())
                .await?
                .expect("the unrelated request must arrive");
            timeout(Duration::from_secs(20), ready).await??;
            release.send(()).unwrap();
        } else {
            timeout(
                Duration::from_secs(20),
                acceptance.as_mut().unwrap().entered(),
            )
            .await?;
            executor.commit_oplog(&worker.agent_id).await?;
            let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            assert!(entries.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "http::types::request::trailers-write")));
            assert!(!entries.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "http::types::request::contents-write")));
        }
        let executor = if scenario == 2 {
            drop(executor);
            context.wait_for_shut_down_executors().await?;
            start(deps, &context).await?
        } else {
            executor
        };
        let status = timeout(
            Duration::from_secs(30),
            executor.invoke_and_await_agent_with_key(
                &component,
                &agent,
                &key,
                "send_intercepted_request",
                data_value!(scenario),
            ),
        )
        .await??
        .into_typed::<u16>()?;
        assert_eq!(status, 200);
        let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let writes: Vec<_> = before
            .iter()
            .filter(|entry| {
                matches!(&entry.entry,
            PublicOplogEntry::Start(start)
                if start.function_name == "http::types::request::contents-write")
            })
            .collect();
        assert_eq!(writes.len(), 1);
        let PublicOplogEntry::Start(write) = &writes[0].entry else {
            unreachable!()
        };
        let accepted =
            HostRequestP3HttpRequestBodyWrite::from_value(write.request.as_ref().unwrap().value())?;
        assert_eq!(accepted.sequence, 0);
        assert_eq!(accepted.offered, 8);
        assert_eq!(
            accepted.outcome,
            SerializableP3HttpWriteOutcome::Completed(8)
        );
        assert_eq!(*uploads.lock().unwrap(), vec![b"deferred".to_vec()]);
        executor.commit_oplog(&worker.agent_id).await?;
        let stored_before = executor.stored_oplog(&worker.agent_id).await;
        drop(executor);
        let executor = start(deps, &context).await?;
        assert_eq!(
            timeout(
                Duration::from_secs(30),
                executor.invoke_and_await_agent(
                    &component,
                    &agent,
                    "stored_send_error",
                    data_value!()
                ),
            )
            .await??
            .into_typed::<String>()?,
            "none"
        );
        let stored_after = executor.stored_oplog(&worker.agent_id).await;
        assert_eq!(
            &stored_after[..stored_before.len()],
            stored_before.as_slice()
        );
        for entries in [&stored_before, &stored_after] {
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| matches!(entry,
                        OplogEntry::CompletionDelivered { start_index, .. }
                            if *start_index == writes[0].oplog_index))
                    .count(),
                1
            );
        }
        assert_eq!(*uploads.lock().unwrap(), vec![b"deferred".to_vec()]);
        assert!(arrived.try_recv().is_err());
        server.abort();
    }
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

    let captured_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured_body_clone = captured_body.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            let route = Router::new().route(
                "/post-example",
                post(move |headers: HeaderMap, body: Bytes| async move {
                    let header = headers
                        .get("X-Test")
                        .map(|h| h.to_str().unwrap().to_string())
                        .unwrap_or("no X-Test header".to_string());
                    let body = String::from_utf8(body.to_vec()).unwrap();
                    {
                        let mut capture = captured_body_clone.lock().unwrap();
                        *capture = Some(body.clone());
                    }
                    format!(
                        "{{ \"percentage\" : 0.25, \"message\": \"response message {header}\" }}"
                    )
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
        .await?;

    let captured_body = captured_body.lock().unwrap().clone().unwrap();

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    assert_eq!(
        result.into_typed::<String>()?,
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

    let captured_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured_body_clone = captured_body.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            let route = Router::new().route(
                "/post-example",
                post(move |headers: HeaderMap, body: Bytes| async move {
                    let header = headers
                        .get("X-Test")
                        .map(|h| h.to_str().unwrap().to_string())
                        .unwrap_or("no X-Test header".to_string());
                    let body = String::from_utf8(body.to_vec()).unwrap();
                    {
                        let mut capture = captured_body_clone.lock().unwrap();
                        *capture = Some(body.clone());
                    }
                    format!(
                        "{{ \"percentage\" : 0.25, \"message\": \"response message {header}\" }}"
                    )
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient3");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
        .await?;
    let captured_body = captured_body.lock().unwrap().clone().unwrap();

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    assert_eq!(
        result.into_typed::<String>()?,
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
    let captured_body: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_body_clone = captured_body.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            let route = Router::new().route(
                "/post-example",
                post(move |headers: HeaderMap, body: Bytes| async move {
                    let header = headers
                        .get("X-Test")
                        .map(|h| h.to_str().unwrap().to_string())
                        .unwrap_or("no X-Test header".to_string());
                    let body = String::from_utf8(body.to_vec()).unwrap();
                    {
                        let mut capture = captured_body_clone.lock().unwrap();
                        capture.push(body.clone());
                    }
                    format!(
                        "{{ \"percentage\" : 0.25, \"message\": \"response message {header}\" }}"
                    )
                }),
            );

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient3");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "run_parallel", data_value!(32u16))
        .await?;
    let mut captured_body = captured_body.lock().unwrap().clone();
    captured_body.sort();

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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
    use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let captured_body: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_body_clone = captured_body.clone();

    // The first 16 requests (the first invocation) are held: each handler
    // registers a release channel keyed by the guest-assigned `X-Test` request
    // id (0..16) and answers only when the test releases it, so the release
    // order is tied to request identity rather than network arrival order.
    // Later requests (the post-restart invocation) respond immediately, as
    // does everything once `holding` is cleared (the releaser gave up), so a
    // straggler cannot block forever after a release timeout.
    let held: Arc<Mutex<std::collections::HashMap<u16, oneshot::Sender<()>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let held_in_server = held.clone();
    let arrivals = Arc::new(AtomicUsize::new(0));
    let arrivals_in_server = arrivals.clone();
    let holding = Arc::new(AtomicBool::new(true));
    let holding_in_server = holding.clone();

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            let route = Router::new().route(
                "/post-example",
                post(move |headers: HeaderMap, body: Bytes| {
                    let held = held_in_server.clone();
                    let arrivals = arrivals_in_server.clone();
                    let holding = holding_in_server.clone();
                    let captured_body = captured_body_clone.clone();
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

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    // Releases the held responses once all 16 concurrent requests (ids 0..16)
    // are in flight, in reverse request-id order, pacing the releases so the
    // completions land in the oplog out of initiation order. On timeout it
    // first stops the holding and drops every held channel so the blocked
    // handlers answer and the invocation cannot hang the test.
    let held_in_releaser = held.clone();
    let holding_in_releaser = holding.clone();
    let response_releaser = spawn(
        async move {
            let all_arrived = timeout(Duration::from_secs(30), async {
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
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient3");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = timeout(
        Duration::from_secs(120),
        executor.invoke_and_await_agent(&component, &agent_id, "run_parallel", data_value!(16u16)),
    )
    .await
    .expect("the first parallel invocation must complete once the held responses are released")?;
    let return_value = result.into_return_value().expect("Expected a return value");
    let SchemaValue::List { elements: lst } = &return_value else {
        panic!("Expected List, got {return_value:?}")
    };
    assert_eq!(lst.len(), 16);
    assert_eq!(captured_body.lock().unwrap().len(), 16);
    response_releaser.await?;

    // The durable record must prove both the overlap and the out-of-order
    // completion the server enforced: all 16 send `Start` entries precede
    // every send `End` entry, and the `End` order is not the `Start` order.
    {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let sends = partition_starts(&oplog, "http::client::send");
        assert_eq!(
            sends.counts(),
            (0, 16, 0),
            "all 16 concurrent sends must complete with an End: {sends:?}"
        );
        let send_starts: std::collections::HashSet<_> = sends.ended.iter().copied().collect();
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

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    // The fresh invocation first forces a full replay of the previous
    // invocation's interleaved concurrent-send records, then runs live.
    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "run_parallel", data_value!(16u16))
        .await?;
    let return_value2 = result2
        .into_return_value()
        .expect("Expected a return value");
    let SchemaValue::List { elements: lst2 } = &return_value2 else {
        panic!("Expected List, got {return_value2:?}")
    };
    assert_eq!(lst2.len(), 16);
    // The replayed sends must be served from the oplog, not re-issued: only
    // the fresh invocation's 16 requests reach the server.
    assert_eq!(captured_body.lock().unwrap().len(), 32);

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let traceparents = Arc::new(Mutex::new(Vec::new()));
    let traceparents_clone = traceparents.clone();

    let http_server = spawn(
        async move {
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

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Restart the executor to force a full oplog replay, then run a fresh invocation: the replay
    // must not re-send the recorded request, and the new live request must again carry a
    // trace-context header.
    drop(executor);
    let executor = start(deps, &context).await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            let route = Router::new().route("/", axum::routing::get(|| async { "hello" }));
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_drop_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "200");

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Restart and invoke again: the first invocation (send + unconsumed drop +
    // deferred span finish) replays fully before the second runs live.
    drop(executor);
    let executor = start(deps, &context).await?;

    let result2 = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_drop_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result2, "200");

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

async fn read_request_headers(stream: &mut tokio::net::TcpStream) -> anyhow::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 256];
    loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    Ok(request)
}

async fn wait_for_peer_close(stream: &mut tokio::net::TcpStream) -> anyhow::Result<bool> {
    let mut byte = [0u8; 1];
    let closed = timeout(Duration::from_secs(5), stream.read(&mut byte)).await?? == 0;
    Ok(closed)
}

/// Like [`wait_for_peer_close`], but tolerates the peer still writing data
/// (e.g. a streamed request body) before aborting: reads and discards bytes
/// until the peer closes the connection or the deadline expires.
async fn wait_for_peer_close_draining_data(
    stream: &mut tokio::net::TcpStream,
) -> anyhow::Result<bool> {
    let mut buffer = [0u8; 4096];
    let closed = timeout(Duration::from_secs(5), async {
        loop {
            if stream.read(&mut buffer).await? == 0 {
                break Ok::<bool, std::io::Error>(true);
            }
        }
    })
    .await??;
    Ok(closed)
}

async fn recv_close_event(
    rx: &mut mpsc::UnboundedReceiver<anyhow::Result<bool>>,
) -> anyhow::Result<bool> {
    timeout(Duration::from_secs(10), rx.recv())
        .await?
        .transpose()
        .map(|closed| closed.unwrap_or(false))
}

/// Partitions every durable `Start` entry with the given public function name
/// by its terminal in the oplog: terminated by `Cancelled`, terminated by
/// `End`, or left without a terminal (`incomplete` — the durable shape of an
/// idempotent call dropped mid-flight, re-executed live on replay).
struct PartitionedStarts {
    cancelled: Vec<golem_common::model::oplog::OplogIndex>,
    ended: Vec<golem_common::model::oplog::OplogIndex>,
    incomplete: Vec<golem_common::model::oplog::OplogIndex>,
}

impl PartitionedStarts {
    fn counts(&self) -> (usize, usize, usize) {
        (
            self.cancelled.len(),
            self.ended.len(),
            self.incomplete.len(),
        )
    }
}

impl std::fmt::Debug for PartitionedStarts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartitionedStarts")
            .field("cancelled", &self.cancelled)
            .field("ended", &self.ended)
            .field("incomplete", &self.incomplete)
            .finish()
    }
}

pub(crate) async fn wait_for_oplog(
    executor: &golem_worker_executor_test_utils::TestWorkerExecutor,
    worker_id: &golem_common::model::OwnedAgentId,
    description: &str,
    predicate: impl Fn(&[golem_common::model::oplog::PublicOplogEntryWithIndex]) -> bool,
) -> anyhow::Result<Vec<golem_common::model::oplog::PublicOplogEntryWithIndex>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        // A pending chunk's Start can follow the guest's last commit. Flush the resident
        // buffer so this checkpoint observes a durable prefix, not the commit race.
        executor.commit_oplog(&worker_id.agent_id).await?;
        let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        if predicate(&oplog) {
            return Ok(oplog);
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the oplog to show {description}: {oplog:#?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Every `Start` of the response-body recorder, which the host spawns for the guest's
/// consume-body call, is numbered under the closest `AgentInvocationStarted` before it: the
/// invocation that was running when the recorder recorded it.
fn assert_body_recorders_numbered_under_their_invocations(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) {
    use golem_common::model::oplog::PublicOplogEntry;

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

fn partition_starts(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    function_name: &str,
) -> PartitionedStarts {
    use golem_common::model::oplog::PublicOplogEntry;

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

fn assert_cancelled_send_spans(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    outcome: golem_common::model::oplog::PublicSpanOutcome,
) {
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
fn assert_cancelled_body_read_entries(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    expected_reads: usize,
) {
    use golem_common::model::oplog::payload::types::SerializableP3HttpBodyChunk;
    use golem_common::model::oplog::{
        HostResponse, HostResponseP3HttpClientConsumeBodyChunk, PublicOplogEntry,
    };

    let sends = partition_starts(oplog, "http::client::send");
    assert_eq!(
        sends.counts(),
        (0, expected_reads, 0),
        "each send must complete with an End: {sends:?}"
    );
    let bodies = partition_starts(oplog, "http::types::response::consume-body");
    assert_eq!(
        bodies.counts(),
        (0, expected_reads, 0),
        "each consume-body parent must complete with an End: {bodies:?}"
    );
    let chunks = partition_starts(oplog, "http::types::response::consume-body-chunk");
    assert_eq!(
        chunks.counts(),
        (0, expected_reads, 0),
        "each guest-cancelled chunk read must complete with an End carrying the Cancelled \
         marker: {chunks:?}"
    );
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

async fn recv_request_event(
    rx: &mut mpsc::UnboundedReceiver<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), rx.recv())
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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();

    let http_server = spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request_tx = request_tx.clone();
                spawn(async move {
                    let result = async {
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
                        let _ = request_tx.send(Ok(()));
                        futures::future::pending::<()>().await;
                        #[allow(unreachable_code)]
                        Ok(())
                    }
                    .await;
                    if let Err(error) = result {
                        let _ = request_tx.send(Err(error));
                    }
                });
            }
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_cancel_pending_body_read",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;

    assert_eq!(result, "cancelled-during-body-read(200)");
    recv_request_event(&mut request_rx).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();

    let http_server = spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request_tx = request_tx.clone();
                spawn(async move {
                    let result = async {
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
                        let _ = request_tx.send(Ok(()));
                        futures::future::pending::<()>().await;
                        #[allow(unreachable_code)]
                        Ok(())
                    }
                    .await;
                    if let Err(error) = result {
                        let _ = request_tx.send(Err(error));
                    }
                });
            }
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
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
    {
        use golem_common::model::oplog::OplogIndex;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_cancelled_body_read_entries(&oplog, 1);
    }

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let result2 = timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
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
    {
        use golem_common::model::oplog::OplogIndex;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_cancelled_body_read_entries(&oplog, 2);
        assert_body_recorders_numbered_under_their_invocations(&oplog);
    }

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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
    chunk_start_index: golem_common::model::oplog::OplogIndex,
    finished_index: golem_common::model::oplog::OplogIndex,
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
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    expected_runs: usize,
    expected_chunk_bytes: &[u8],
) -> Vec<DiscardedChunkEntries> {
    use golem_common::model::oplog::payload::types::SerializableP3HttpBodyChunk;
    use golem_common::model::oplog::{
        HostResponse, HostResponseP3HttpClientConsumeBodyChunk, PublicOplogEntry,
    };

    let sends = partition_starts(oplog, "http::client::send");
    // Each run performs three sends: /gated-body, /cancel-signal and
    // /cancel-done, all completing normally.
    assert_eq!(
        sends.counts(),
        (0, expected_runs * 3, 0),
        "each send must complete with an End: {sends:?}"
    );
    let bodies = partition_starts(oplog, "http::types::response::consume-body");
    assert_eq!(
        bodies.counts(),
        (0, expected_runs, 0),
        "each consume-body parent must complete with an End: {bodies:?}"
    );
    let chunks = partition_starts(oplog, "http::types::response::consume-body-chunk");
    assert_eq!(
        chunks.counts(),
        (0, expected_runs, 0),
        "each gated chunk read must complete with an End persisting the Data chunk: {chunks:?}"
    );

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
    gate: &mut golem_worker_executor_test_utils::ConsumeBodyChunkEndGateHandle,
    gated_rx: &mut mpsc::UnboundedReceiver<anyhow::Result<()>>,
    done_rx: &mut mpsc::UnboundedReceiver<anyhow::Result<()>>,
    cancel_signal_release: &tokio::sync::Semaphore,
) -> anyhow::Result<()> {
    assert_eq!(
        cancel_signal_release.available_permits(),
        0,
        "each round must withhold cancellation until its own chunk is persisted"
    );
    recv_request_event(gated_rx).await?;
    timeout(Duration::from_secs(10), gate.appended()).await?;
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    const RESPONSE: &str = "replay-tail-body";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let request_count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let host_http_port = listener.local_addr()?.port();
    let http_server = spawn({
        let request_count = request_count.clone();
        async move {
            let route = Router::new().route(
                "/",
                axum::routing::get(move || {
                    let request_count = request_count.clone();
                    async move {
                        request_count.fetch_add(1, Ordering::SeqCst);
                        RESPONSE
                    }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span()
    });

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let first = executor
        .invoke_and_await_agent(&component, &agent_id, "get_idempotent", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(first, format!("200 {RESPONSE}"));

    executor.simulated_crash(&worker_id).await?;

    let second = timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent(&component, &agent_id, "get_idempotent", data_value!()),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(second, format!("200 {RESPONSE}"));
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "replay must not reissue the completed call and the new live call must run once"
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    const RESPONSE: &str = "recovered-body";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let request_count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let host_http_port = listener.local_addr()?.port();
    let http_server = spawn({
        let request_count = request_count.clone();
        async move {
            let route = Router::new().route(
                "/",
                axum::routing::get(move || {
                    let request_count = request_count.clone();
                    async move {
                        request_count.fetch_add(1, Ordering::SeqCst);
                        RESPONSE
                    }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span()
    });

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_consume_body_scope_start(&worker_id.agent_id)
        .await;

    executor
        .invoke_agent_with_key(&component, &agent_id, &key, "get_idempotent", data_value!())
        .await?;
    timeout(Duration::from_secs(20), gate.reached()).await?;
    assert_eq!(request_count.load(Ordering::SeqCst), 1);

    let before_restart = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        partition_starts(&before_restart, "http::client::send").counts(),
        (0, 1, 0)
    );
    assert_eq!(
        partition_starts(&before_restart, "http::types::response::consume-body").counts(),
        (0, 0, 0)
    );

    gate.abort_append();
    drop(gate);
    drop(executor);
    let executor = start(deps, &context).await?;
    let result = timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "get_idempotent",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;

    assert_eq!(result, format!("200 {RESPONSE}"));
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "recovery must perform exactly one body re-issue"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        partition_starts(&oplog, "http::client::send").counts(),
        (0, 1, 0),
        "the body re-issue must not record a second guest-visible send"
    );
    assert_eq!(
        partition_starts(&oplog, "http::types::response::consume-body").counts(),
        (0, 1, 0)
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();
    Ok(())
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BODY_FIRST: &[u8] = b"streamed";
    const BODY_REST: &[u8] = b"-body";
    const RESPONSE: &str = "streamed-body";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let request_count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let host_http_port = listener.local_addr()?.port();
    let (first_chunk_tx, mut first_chunk_rx) = mpsc::unbounded_channel();
    let rest_release = Arc::new(tokio::sync::Semaphore::new(0));

    let http_server = spawn({
        let request_count = request_count.clone();
        let rest_release = rest_release.clone();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request_count = request_count.clone();
                let rest_release = rest_release.clone();
                let first_chunk_tx = first_chunk_tx.clone();
                spawn(
                    async move {
                        let result = async {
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
                                stream.write_all(BODY_FIRST).await?;
                                stream.flush().await?;
                                let _ = first_chunk_tx.send(Ok(()));
                                let _permit = rest_release.acquire().await?;
                                stream.write_all(BODY_REST).await?;
                            } else {
                                stream.write_all(BODY_FIRST).await?;
                                stream.write_all(BODY_REST).await?;
                            }
                            stream.flush().await?;
                            Ok(())
                        }
                        .await;
                        if let Err(error) = result {
                            let _ = first_chunk_tx.send(Err(error));
                        }
                    }
                    .in_current_span(),
                );
            }
        }
        .in_current_span()
    });

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_consume_body_scope_end(&worker_id.agent_id)
        .await;

    executor
        .invoke_agent_with_key(&component, &agent_id, &key, "get_idempotent", data_value!())
        .await?;
    recv_request_event(&mut first_chunk_rx).await?;
    rest_release.add_permits(1);
    timeout(Duration::from_secs(20), gate.reached()).await?;
    assert_eq!(request_count.load(Ordering::SeqCst), 1);

    let before_restart = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        partition_starts(&before_restart, "http::client::send").counts(),
        (0, 1, 0)
    );
    assert_eq!(
        partition_starts(&before_restart, "http::types::response::consume-body").counts(),
        (0, 0, 1),
        "the consume-body scope must have a committed Start but no End before the crash"
    );

    gate.abort_append();
    drop(gate);
    drop(executor);
    let executor = start(deps, &context).await?;
    let result = timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "get_idempotent",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;

    assert_eq!(result, format!("200 {RESPONSE}"));
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        1,
        "recovery replays the recorded body and EOF and must not re-issue the request"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        partition_starts(&oplog, "http::client::send").counts(),
        (0, 1, 0),
        "the retained recovery must not record a second guest-visible send"
    );
    let bodies = partition_starts(&oplog, "http::types::response::consume-body");
    assert_eq!(
        bodies.counts(),
        (0, 1, 0),
        "the pre-crash consume-body scope continues live under its recorded Start and \
         completes with an End; no second scope and no incomplete leftover: {bodies:?}"
    );
    assert!(
        !oplog.iter().any(|entry| matches!(
            entry.entry,
            golem_common::model::oplog::PublicOplogEntry::Revert(_)
        )),
        "call-local consume-body recovery must not roll back any history"
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    // A fresh invocation forces Store reconstruction; looking up the completed key alone could
    // return its persisted result without replaying the repaired history.
    drop(executor);
    let executor = start(deps, &context).await?;
    let next_key = IdempotencyKey::fresh();
    let replayed = timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &next_key,
            "get_idempotent",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(replayed, format!("200 {RESPONSE}"));
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "only the new invocation may issue another HTTP request after reconstruction"
    );

    drop(executor);
    http_server.abort();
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let request_count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let host_http_port = listener.local_addr()?.port();
    let http_server = spawn({
        let request_count = request_count.clone();
        async move {
            let route = Router::new().route(
                "/early-response",
                axum::routing::put(move || {
                    let request_count = request_count.clone();
                    async move {
                        request_count.fetch_add(1, Ordering::SeqCst);
                        "early-body"
                    }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span()
    });

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_consume_body_scope_start(&worker_id.agent_id)
        .await;

    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "put_with_p3_body_open_until_response_read",
            data_value!(),
        )
        .await?;
    timeout(Duration::from_secs(20), gate.reached()).await?;
    assert_eq!(request_count.load(Ordering::SeqCst), 1);

    gate.abort_append();
    drop(gate);
    drop(executor);

    let executor = start(deps, &context).await?;
    let invocation = spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent_id,
                    &key,
                    "put_with_p3_body_open_until_response_read",
                    data_value!(),
                )
                .await
        }
        .in_current_span()
    });
    executor
        .wait_for_status(&worker_id, AgentStatus::Retrying, Duration::from_secs(20))
        .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        1,
        "full-duplex recovery refusal must not re-issue the request"
    );
    invocation.abort();
    let _ = invocation.await;

    drop(executor);
    http_server.abort();
    Ok(())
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
    const GATED_CHUNK: &[u8] = b"gated-first-chunk";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let (gated_tx, mut gated_rx) = mpsc::unbounded_channel();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let cancel_signal_release = Arc::new(tokio::sync::Semaphore::new(0));

    let http_server = spawn({
        let cancel_signal_release = cancel_signal_release.clone();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let gated_tx = gated_tx.clone();
                let done_tx = done_tx.clone();
                let cancel_signal_release = cancel_signal_release.clone();
                spawn(
                    async move {
                        let result = async {
                            let request = read_request_headers(&mut stream).await?;
                            if request.starts_with(b"GET /gated-body ") {
                                // Headers plus one body data chunk; the rest of
                                // the declared body never arrives, so the next
                                // upstream read stalls while the persisted chunk
                                // sits at the gated delivery boundary.
                                stream
                                    .write_all(
                                        b"HTTP/1.1 200 OK\r\ncontent-length: 1048576\r\n\r\n",
                                    )
                                    .await?;
                                stream.write_all(GATED_CHUNK).await?;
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
                                anyhow::bail!(
                                    "unexpected request: {}",
                                    String::from_utf8_lossy(&request)
                                );
                            }
                            Ok(())
                        }
                        .await;
                        if let Err(error) = result {
                            let _ = gated_tx.send(Err(error));
                        }
                    }
                    .in_current_span(),
                );
            }
        }
        .in_current_span()
    });

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    // Arm the gate before the invocation that performs the gated read.
    let mut gate = executor
        .gate_first_consume_body_chunk_end(&worker_id.agent_id)
        .await;

    let invocation = timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_cancel_body_read_after_signal",
            data_value!(),
        ),
    );
    let (result, round) = tokio::join!(
        invocation,
        drive_gated_body_discard_round(
            &mut gate,
            &mut gated_rx,
            &mut done_rx,
            &cancel_signal_release,
        )
    );
    round?;
    let result = result??.into_typed::<String>()?;
    // The guest must observe the cancellation, never the gated bytes.
    assert_eq!(result, "cancelled-after-signal(200, 200) done=200");

    {
        let oplog = settled_oplog(&executor, &worker_id).await?;
        assert_discarded_body_chunk_entries(&oplog, 1, GATED_CHUNK);
    }
    executor.check_oplog_is_queryable(&worker_id).await?;

    // Restart the executor: the second invocation first replays the recorded
    // run — where the replay-discarded chunk must park instead of being
    // re-delivered to the deterministic guest — and then runs a second gated
    // live round on top of it.
    drop(executor);
    let executor = start(deps, &context).await?;
    let mut gate = executor
        .gate_first_consume_body_chunk_end(&worker_id.agent_id)
        .await;

    let invocation = timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_cancel_body_read_after_signal",
            data_value!(),
        ),
    );
    let (result2, round2) = tokio::join!(
        invocation,
        drive_gated_body_discard_round(
            &mut gate,
            &mut gated_rx,
            &mut done_rx,
            &cancel_signal_release,
        )
    );
    round2?;
    let result2 = result2??.into_typed::<String>()?;
    assert_eq!(result2, "cancelled-after-signal(200, 200) done=200");

    // The replayed first run kept its durable shape (no re-delivery, no new
    // entries for it) and the second live run recorded the identical shape.
    {
        let oplog = settled_oplog(&executor, &worker_id).await?;
        let runs = assert_discarded_body_chunk_entries(&oplog, 2, GATED_CHUNK);
        assert!(
            runs[0].finished_index < runs[1].chunk_start_index,
            "the two gated runs must be recorded in separate invocations \
             (first finished at {}, second chunk Start at {})",
            runs[0].finished_index,
            runs[1].chunk_start_index
        );
    }
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

/// The oplog of `worker_id` once every invocation with a recorded result settled. An invocation
/// can settle after its caller got the result.
pub(crate) async fn settled_oplog(
    executor: &(impl TestDsl + Sync),
    worker_id: &golem_common::model::OwnedAgentId,
) -> anyhow::Result<Vec<golem_common::model::oplog::PublicOplogEntryWithIndex>> {
    timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            let finished = oplog
                .iter()
                .filter(|e| matches!(e.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .count();
            let settled = oplog
                .iter()
                .filter(|e| matches!(e.entry, PublicOplogEntry::AgentInvocationSettled(_)))
                .count();
            if finished == settled {
                return Ok(oplog);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?
}

fn completion_delivered_index(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    start_index: OplogIndex,
) -> Option<OplogIndex> {
    oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::CompletionDelivered(params) if params.start_index == start_index => {
            Some(entry.oplog_index)
        }
        _ => None,
    })
}

fn assert_cancel_signal_precedes_body_delivery(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) {
    let sends = partition_starts(oplog, "http::client::send");
    assert_eq!(
        sends.counts(),
        (0, 2, 0),
        "the body and cancellation-signal sends must complete: {sends:?}"
    );
    let chunks = partition_starts(oplog, "http::types::response::consume-body-chunk");
    assert_eq!(
        chunks.counts(),
        (0, 1, 0),
        "the cancelled read must retain its completed Data child: {chunks:?}"
    );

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
    gate: &mut golem_worker_executor_test_utils::ConsumeBodyChunkEndGateHandle,
    reply_gate: &mut golem_worker_executor_test_utils::ConsumeBodyReplyDeferHandle,
    gated_rx: &mut mpsc::UnboundedReceiver<anyhow::Result<()>>,
    cancel_signal_release: &tokio::sync::Semaphore,
) -> anyhow::Result<()> {
    recv_request_event(gated_rx).await?;
    timeout(Duration::from_secs(10), gate.appended()).await?;
    gate.release();
    timeout(Duration::from_secs(10), reply_gate.deferred()).await?;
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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let host_http_port = listener.local_addr()?.port();
    let (gated_tx, mut gated_rx) = mpsc::unbounded_channel();
    let cancel_signal_release = Arc::new(tokio::sync::Semaphore::new(0));

    let http_server = spawn({
        let cancel_signal_release = cancel_signal_release.clone();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let gated_tx = gated_tx.clone();
                let cancel_signal_release = cancel_signal_release.clone();
                spawn(
                    async move {
                        let result = async {
                            let request = read_request_headers(&mut stream).await?;
                            if request.starts_with(b"GET /gated-body ") {
                                stream
                                    .write_all(
                                        b"HTTP/1.1 200 OK\r\ncontent-length: 1048576\r\n\r\n",
                                    )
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
                                anyhow::bail!(
                                    "unexpected request: {}",
                                    String::from_utf8_lossy(&request)
                                );
                            }
                            Ok(())
                        }
                        .await;
                        if let Err(error) = result {
                            let _ = gated_tx.send(Err(error));
                        }
                    }
                    .in_current_span(),
                );
            }
        }
        .in_current_span()
    });

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let mut gate = executor
        .gate_first_consume_body_chunk_end(&worker_id.agent_id)
        .await;
    let mut reply_gate = executor
        .defer_first_consume_body_reply(&worker_id.agent_id)
        .await;

    let invocation = timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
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

    {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_cancel_signal_precedes_body_delivery(&oplog);
    }

    drop(executor);
    let executor = start(deps, &context).await?;

    let result = timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent(&component, &agent_id, "stored_send_error", data_value!()),
    )
    .await??;
    assert_eq!(result.into_typed::<String>()?, "none");

    {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_cancel_signal_precedes_body_delivery(&oplog);
    }
    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_cancel_before_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "cancelled-before-response");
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
    {
        use golem_common::model::oplog::OplogIndex;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let sends = partition_starts(&oplog, "http::client::send");
        assert_eq!(
            sends.counts(),
            (1, 0, 0),
            "the dropped pending GET must record exactly one Cancelled terminal: \
             {sends:?}"
        );
        assert_cancelled_send_spans(
            &oplog,
            golem_common::model::oplog::PublicSpanOutcome::Cancelled,
        );
    }

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let result2 = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_cancel_before_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result2, "cancelled-before-response");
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
    {
        use golem_common::model::oplog::OplogIndex;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let sends = partition_starts(&oplog, "http::client::send");
        assert_eq!(
            sends.counts(),
            (2, 0, 0),
            "both cancelled GET sends must retain their Cancelled terminals: {sends:?}"
        );
        assert_cancelled_send_spans(
            &oplog,
            golem_common::model::oplog::PublicSpanOutcome::Cancelled,
        );
    }

    executor.check_oplog_is_queryable(&worker_id).await?;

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
    use golem_common::model::oplog::OplogIndex;
    use golem_worker_executor_test_utils::ReplayAdmissionStage as Stage;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "post_and_cancel_before_response_then_checkpoint",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "cancelled-before-response");
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    drop(executor);
    let executor = start(deps, &context).await?;

    let mut send_admission = executor.gate_next_replay_access_admission(
        &worker_id.agent_id,
        "client::send",
        Stage::AfterScope,
    );
    let mut cancel_timer = executor.gate_next_replay_access_admission(
        &worker_id.agent_id,
        "monotonic-clock::wait-for",
        Stage::BeforeScope,
    );
    let invocation = executor.invoke_and_await_agent(
        &component,
        &agent_id,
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
            &worker_id.agent_id,
            "monotonic-clock::wait-for",
            Stage::BeforeScope,
        );
        cancel_timer.release();
        checkpoint.entered().await;
        send_admission.release();
        checkpoint.release();
    };
    let (result2, ()) = timeout(Duration::from_secs(30), async {
        tokio::join!(invocation, coordinate)
    })
    .await
    .map_err(|_| anyhow::anyhow!("replayed invocation hung"))?;
    assert_eq!(
        result2?.into_typed::<String>()?,
        "cancelled-before-response"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        2,
        "completed replay must not re-issue the POST"
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let sends = partition_starts(&oplog, "http::client::send");
    assert_eq!(
        sends.counts(),
        (2, 0, 0),
        "the replayed and fresh sends must retain Start + Cancelled pairs: {sends:?}"
    );
    assert_cancelled_send_spans(
        &oplog,
        golem_common::model::oplog::PublicSpanOutcome::Cancelled,
    );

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
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "post_and_cancel_before_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "cancelled-before-response");
    assert!(
        recv_close_event(&mut closed_rx).await?,
        "dropping the pending response future must close the in-flight request connection"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    // A non-idempotent send uses the `Cancellable` drop policy: dropping the
    // pending response future records a `Cancelled` terminal for the
    // committed `Start`, so replay never re-issues the POST.
    {
        use golem_common::model::oplog::OplogIndex;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let sends = partition_starts(&oplog, "http::client::send");
        assert_eq!(
            sends.counts(),
            (1, 0, 0),
            "the dropped pending non-idempotent send must record exactly one Start + \
             Cancelled pair: {sends:?}"
        );
        assert_cancelled_send_spans(
            &oplog,
            golem_common::model::oplog::PublicSpanOutcome::Cancelled,
        );
    }

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let result2 = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "post_and_cancel_before_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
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
    {
        use golem_common::model::oplog::OplogIndex;
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let sends = partition_starts(&oplog, "http::client::send");
        assert_eq!(
            sends.counts(),
            (2, 0, 0),
            "the replayed and the fresh cancelled non-idempotent sends must both record \
             Start + Cancelled pairs: {sends:?}"
        );
        assert_cancelled_send_spans(
            &oplog,
            golem_common::model::oplog::PublicSpanOutcome::Cancelled,
        );
        assert!(
            oplog
                .iter()
                .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_))),
            "replaying a cancelled POST must not require a worker-level retry: {oplog:?}"
        );
    }

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (replayed_tx, mut replayed_rx) = mpsc::unbounded_channel();
    let (closed_tx, mut closed_rx) = mpsc::unbounded_channel();

    let http_server = spawn(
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

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let before_invocation = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            if oplog
                .iter()
                .any(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            {
                break Ok::<_, anyhow::Error>(
                    oplog
                        .last()
                        .map(|entry| entry.oplog_index)
                        .unwrap_or(OplogIndex::INITIAL),
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let fiber = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "get_and_read_body_chunked",
                    data_value!(),
                )
                .await
        }
        .in_current_span(),
    );

    // Request arrival alone does not prove that the durable send is still open. Commit the live
    // oplog until the send Start is visible under one unfinished retained invocation.
    recv_request_event(&mut request_rx).await?;
    let (send_start, invocation_start) = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let terminal_starts = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) => Some(end.start_index),
                    PublicOplogEntry::Cancelled(cancelled) => Some(cancelled.start_index),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            let send_starts = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if entry.oplog_index > before_invocation
                            && start.function_name == "http::client::send" =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            let invocation_starts = oplog
                .iter()
                .filter(|entry| entry.oplog_index > before_invocation)
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationStarted(_) => Some(entry.oplog_index),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let invocation_finished = oplog
                .iter()
                .filter(|entry| entry.oplog_index > before_invocation)
                .filter(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                })
                .count();
            if send_starts.len() == 1
                && !terminal_starts.contains(&send_starts[0])
                && invocation_starts.len() == 1
                && invocation_finished == 0
            {
                break Ok::<_, anyhow::Error>((send_starts[0], invocation_starts[0]));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    executor.interrupt(&worker_id).await?;

    let result = fiber.await?;
    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(
        err_msg.contains("Interrupted via the Golem API"),
        "Expected interruption error, got: {err_msg}"
    );

    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;

    assert!(
        recv_close_event(&mut closed_rx).await?,
        "interrupting the worker must abort the in-flight HTTP request connection"
    );
    let before_resume = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        before_resume.iter().all(|entry| !matches!(
            &entry.entry,
            PublicOplogEntry::End(end) if end.start_index == send_start
        )),
        "the captured send Start must have no End before resume"
    );
    assert!(
        before_resume.iter().all(|entry| !matches!(
            &entry.entry,
            PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == send_start
        )),
        "the captured send Start must have no Cancelled terminal before resume"
    );
    assert_eq!(
        before_resume
            .iter()
            .filter(|entry| entry.oplog_index > before_invocation)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(_) => Some(entry.oplog_index),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![invocation_start],
        "the retained invocation identity must not change before resume"
    );
    assert_eq!(
        before_resume
            .iter()
            .filter(|entry| entry.oplog_index > before_invocation)
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            })
            .count(),
        0,
        "the retained invocation must remain unfinished before resume"
    );

    // Resuming the worker retries the interrupted invocation live; the server
    // responds this time.
    executor.resume(&worker_id, false).await?;
    tokio::time::timeout(Duration::from_secs(30), replayed_rx.recv())
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("http server stopped before the retained invocation reconnected")
        })?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;

    let after_resume = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        after_resume
            .iter()
            .filter(|entry| entry.oplog_index > before_invocation)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(_) => Some(entry.oplog_index),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![invocation_start],
        "resume must continue the original retained invocation before fresh work"
    );
    assert_eq!(
        after_resume
            .iter()
            .filter(|entry| entry.oplog_index > before_invocation)
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            })
            .count(),
        1,
        "the retained invocation must record one terminal before fresh work"
    );
    let send_starts = after_resume
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if entry.oplog_index > before_invocation
                    && start.function_name == "http::client::send" =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let ended_starts = after_resume
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => Some(end.start_index),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let cancelled_starts = after_resume
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancelled) => Some(cancelled.start_index),
            _ => None,
        })
        .collect::<HashSet<_>>();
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
    assert!(
        ended_starts.contains(&send_start),
        "the retained replay of the captured send Start must carry the End"
    );
    assert!(!cancelled_starts.contains(&send_start));
    assert!(
        revert_regions
            .iter()
            .all(|region| !region.contains(send_start)),
        "the settled send Start must be in retained history"
    );

    let result2 = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_read_body_chunked",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result2, "200 hi");

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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
    use golem_worker_executor::services::golem_config::{
        HttpClientConfig, HttpClientEnabledConfig,
    };
    use golem_worker_executor_test_utils::start_with_http_client_config;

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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);

    let http_server = spawn(
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request_tx = request_tx.clone();
                let mut release_rx = release_rx.clone();
                spawn(async move {
                    let result = async {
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
                    .await;
                    if let Err(error) = result {
                        let _ = request_tx.send(Err(error));
                    }
                });
            }
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_drop_body_after_first_chunk",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_partial_body_drop_result(&result);
    recv_request_event(&mut request_rx).await?;
    let _ = release_tx.send(true);

    let result2_live = timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_drop_body_after_first_chunk",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_partial_body_drop_result(&result2_live);
    recv_request_event(&mut request_rx).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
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

    let result3_after_restart = timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_drop_body_after_first_chunk",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_partial_body_drop_result(&result3_after_restart);
    recv_request_event(&mut request_rx).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            // Respond immediately without reading the request body, so the
            // response head can arrive while the (short) upload is still open.
            let route = Router::new().route("/", post(|| async { "ok" }));
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "post_with_short_body_transmission_error",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(
        result.contains("transmit=Err(ErrorCode::HttpRequestBodySize(Some(5)))"),
        "the live transmission future must observe the content-length mismatch, got: {result}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Restart and invoke again: the first invocation — including the recorded
    // `body-transmission` Start/End — replays fully before the second runs
    // live. Replay fails with an unexpected-oplog-entry error if the
    // transmission entries are not claimed at the same positions, and the
    // replayed guest awaits the transmission future, so it must resolve from
    // the recorded terminal for the replay to complete at all.
    drop(executor);
    let executor = start(deps, &context).await?;

    let result2 = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "post_with_short_body_transmission_error",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(
        result2.contains("transmit=Err(ErrorCode::HttpRequestBodySize(Some(5)))"),
        "the post-restart transmission future must observe the same recorded error, got: {result2}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

/// A `client::send` failing with a *permanent* `ErrorCode` (a TLS handshake
/// against a plain-HTTP server) must be recorded durably: the guest observes
/// the error exactly once live (permanent HTTP errors are not retried at the
/// worker level, so the server sees a single connection), the oplog contains a
/// completed `Start`/`End` pair for the send, and after a restart the recorded
/// invocation replays the same `ErrorCode` from the oplog without any new
/// network attempt.
#[test]
#[tracing::instrument]
async fn outgoing_http_send_permanent_error_is_recorded_and_replayed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::OplogIndex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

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

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "send_with_permanent_error",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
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
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let sends = partition_starts(&oplog, "http::client::send");
    assert_eq!(
        sends.counts(),
        (0, 1, 0),
        "the failed send must be recorded as exactly one Start completed by an End — not \
         cancelled, not orphaned: {sends:?}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Restart: the recorded invocation (including the failed send) replays
    // from the oplog before the next invocation runs. The stored agent state
    // must be rebuilt to the same error string without any new connection to
    // the server.
    drop(executor);
    let executor = start(deps, &context).await?;

    let stored = executor
        .invoke_and_await_agent(&component, &agent_id, "stored_send_error", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        stored, result,
        "replay must rebuild the same recorded send error"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "replaying the failed send must not hit the network"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

/// Replay roundtrip of a successful send: the guest performs a GET and stores
/// the full response — status, a distinctive response header, and the body —
/// in agent state. After an executor restart, the recorded invocation replays
/// from the oplog and must rebuild the identical status/header/body without
/// any new network request.
#[test]
#[tracing::instrument]
async fn outgoing_http_full_response_is_replayed_without_network(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::OplogIndex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The guest reads at most 1024 bytes. Exercise a frame with a retained suffix rather than
    // allowing a whole-frame destination buffer to mask incorrect read observation.
    let body = format!("{}end", "0123456789abcdef".repeat(257));
    let expected = format!("status=200;x-resp-test=distinctive-header-value;body={body}");
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_in_server = requests.clone();

    let http_server = spawn(
        async move {
            let route = Router::new().route(
                "/full-response",
                axum::routing::get(move || {
                    let requests = requests_in_server.clone();
                    let body = body.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        ([("x-resp-test", "distinctive-header-value")], body)
                    }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_and_store_full_response",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, expected);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // The send and its body consumption must be durable and complete.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let sends = partition_starts(&oplog, "http::client::send");
    assert_eq!(
        sends.counts(),
        (0, 1, 0),
        "the successful send must be recorded as a completed Start/End pair: {sends:?}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Restart: replaying the recorded invocation must rebuild the identical
    // stored status/header/body from the oplog without hitting the network.
    drop(executor);
    let executor = start(deps, &context).await?;

    let stored = executor
        .invoke_and_await_agent(&component, &agent_id, "stored_full_response", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        stored, result,
        "replay must rebuild the same recorded status, response header, and body"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "replaying the recorded send must not issue a new network request"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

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
    use std::sync::atomic::{AtomicUsize, Ordering};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let cancel_body = method == "get_and_cancel_body_ignoring_trailers";
    let server = spawn(async move {
        let route = Router::new().route(
            "/full-response",
            axum::routing::get(move || {
                let requests = server_requests.clone();
                async move {
                    let first =
                        Bytes::from(format!("{}-body", requests.fetch_add(1, Ordering::SeqCst)));
                    if cancel_body {
                        use futures::StreamExt;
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
        axum::serve(listener, route).await.unwrap();
    });
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, method, data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "status=200;x-resp-test=;body=0-body");

    // The invocation can settle after its caller got the result, so wait for the settlement.
    let invocation_id = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(m)
                    if m.method_name.replace('-', "_") == method =>
                {
                    Some(m.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("the method invocation started");
    let settled = |oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
        oplog.iter().position(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationSettled(params)
                    if params.invocation_id == invocation_id)
        })
    };
    let (oplog, settled) = timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            if let Some(settled) = settled(&oplog) {
                return Ok::<_, anyhow::Error>((oplog, settled));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let parents = partition_starts(&oplog, "http::types::response::consume-body");
    assert_eq!(parents.counts(), (0, 1, 0), "{parents:?}");
    let chunks = partition_starts(&oplog, "http::types::response::consume-body-chunk");
    if cancel_body {
        use golem_common::model::oplog::payload::types::SerializableP3HttpBodyChunk;
        use golem_common::model::oplog::{HostResponse, HostResponseP3HttpClientConsumeBodyChunk};

        assert_eq!(
            chunks.counts(),
            (0, 2, 0),
            "data and cancelled reads must persist"
        );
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
    drop(executor);

    // Two restarts exercise both the original markerless tail and its later settlement.
    for _ in 0..2 {
        let executor = start(deps, &context).await?;
        let stored = executor
            .invoke_and_await_agent(&component, &agent_id, "stored_full_response", data_value!())
            .await?
            .into_typed::<String>()?;
        assert_eq!(stored, result);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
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
        executor.check_oplog_is_queryable(&worker_id).await?;
        drop(executor);
    }
    server.abort();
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();

    let http_server = spawn(
        async move {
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

            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient2");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let key = IdempotencyKey::new("177db03d-3234-4a04-8d03-e8d042348abd".to_string());
    let result = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, "run", data_value!())
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let sends = partition_starts(&oplog, "http::client::send");
    assert_eq!(
        sends.counts(),
        (0, 1, 0),
        "the request must have exactly one completed durable send: {sends:?}"
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    // The injected key is derived from the invocation idempotency key and the send's own
    // physical host-call `Start` index. Derive the expectation from that persisted index rather
    // than from a fixed position, because unrelated invocation bookkeeping may add or remove
    // entries before the send without changing this contract.
    let stored_key = executor
        .external_invocation_key(&worker_id.agent_id, &key, "run")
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
    drop(executor);
    let executor = start(deps, &context).await?;

    let replayed_result = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, "run", data_value!())
        .await?;
    assert_eq!(replayed_result.into_typed::<String>()?, expected_response);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // A fresh invocation after the restart replays the first invocation (including the durable
    // send) and then performs a new live request, which derives a different key from its own
    // durable call position.
    let fresh_result = executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
        .await?
        .into_typed::<String>()?;
    assert!(
        fresh_result.starts_with("200 ExampleResponse { percentage: 0.0, message: Some("),
        "unexpected response for the post-restart invocation: {fresh_result}"
    );
    assert_ne!(fresh_result, expected_response);
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

#[test]
#[test_r::timeout("3m")]
async fn outgoing_http_commits_random_key_before_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::OplogEntry;
    use golem_worker_executor::services::golem_config::OplogConfig;
    use golem_worker_executor_test_utils::start_with_oplog_config;
    use std::sync::atomic::{AtomicBool, Ordering};

    for explicit_key in [true, false] {
        let context = TestContext::new(last_unique_id);
        // A threshold flush must not accidentally supply the pre-dispatch barrier.
        let config = OplogConfig {
            max_operations_before_commit: 100_000,
            ..Default::default()
        };
        let executor = start_with_oplog_config(deps, &context, Some(config.clone())).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let effects = Arc::new(Mutex::new(HashSet::new()));
        let (arrived, mut requests) = mpsc::unbounded_channel();
        let server = tokio_util::task::AbortOnDropHandle::new(spawn({
            let effects = effects.clone();
            async move {
                let first_attempt = Arc::new(AtomicBool::new(true));
                let route = Router::new().route(
                    "/reservations",
                    post(move |headers: HeaderMap| {
                        let effects = effects.clone();
                        let arrived = arrived.clone();
                        let first_attempt = first_attempt.clone();
                        async move {
                            let key = headers["idempotency-key"].to_str().unwrap().to_string();
                            let reservation =
                                headers["x-reservation-id"].to_str().unwrap().to_string();
                            effects.lock().unwrap().insert(key.clone());
                            arrived.send((key, reservation)).unwrap();
                            if first_attempt.swap(false, Ordering::SeqCst) {
                                // The receiver applied the effect, but the executor sees no response.
                                std::future::pending::<()>().await;
                            }
                            http::StatusCode::NO_CONTENT
                        }
                    }),
                );
                axum::serve(listener, route).await.unwrap();
            }
        }));
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let agent = agent_key!("HttpClient");
        let worker = executor
            .start_agent_with(
                &component.id,
                agent.clone(),
                HashMap::from([("PORT".to_string(), port.to_string())]),
                Vec::new(),
            )
            .await?;
        let invocation_key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                &invocation_key,
                "send_with_random_key",
                data_value!(explicit_key),
            )
            .await?;
        let first = timeout(Duration::from_secs(30), requests.recv())
            .await?
            .unwrap();
        if explicit_key {
            assert_eq!(first.0, first.1);
        }
        // Read storage, not the live oplog handle, which also contains buffered entries.
        let stored = executor.stored_oplog(&worker.agent_id).await;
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
        drop(executor);

        let executor = start_with_oplog_config(deps, &context, Some(config)).await?;
        let recovered = timeout(
            Duration::from_secs(30),
            executor.invoke_and_await_agent_with_key(
                &component,
                &agent,
                &invocation_key,
                "send_with_random_key",
                data_value!(explicit_key),
            ),
        )
        .await??
        .into_typed::<String>()?;
        let second = timeout(Duration::from_secs(30), requests.recv())
            .await?
            .unwrap();
        assert_eq!(
            second, first,
            "recovery must preserve both the key and guest input"
        );
        assert_eq!(recovered, first.1);
        assert_eq!(
            effects.lock().unwrap().len(),
            1,
            "the receiver must apply one reservation"
        );
        let fresh = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "send_with_random_key",
                data_value!(explicit_key),
            )
            .await?
            .into_typed::<String>()?;
        let third = timeout(Duration::from_secs(30), requests.recv())
            .await?
            .unwrap();
        assert_ne!(third.0, first.0, "a fresh invocation needs a distinct key");
        assert_eq!(fresh, third.1);
        assert_eq!(effects.lock().unwrap().len(), 2);
        executor.check_oplog_is_queryable(&worker).await?;
        drop(executor);
        drop(server);
    }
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
    use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let host_http_port = listener.local_addr().unwrap().port();

    let http_server = spawn(
        async move {
            let route = Router::new().route(
                "/spawned",
                axum::routing::get(|| async { "spawned-response" }),
            );
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_in_spawned_task_after_return",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "spawned");

    // The spawned task's durable send must be recorded *within* the method invocation: a
    // completed `Start`(http::client::send)/`End` pair between the method's
    // `AgentInvocationStarted` and its `AgentInvocationSettled` entry (there is also an earlier
    // agent-initialization invocation in the oplog, so anchor on the method's own window). The
    // invocation can settle after its caller got the result, so wait for the settlement.
    let (started_index, invocation_id) = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|e| match &e.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(m)
                    if m.method_name.replace('-', "_") == "get_in_spawned_task_after_return" =>
                {
                    Some((e.oplog_index, m.invocation_id))
                }
                _ => None,
            },
            _ => None,
        })
        .expect("expected an AgentInvocationStarted entry for the method invocation");
    let settled_index = |oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
        oplog.iter().find_map(|e| match &e.entry {
            PublicOplogEntry::AgentInvocationSettled(params)
                if params.invocation_id == invocation_id =>
            {
                Some(e.oplog_index)
            }
            _ => None,
        })
    };
    let (oplog, settled_index) = timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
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
    drop(executor);
    let executor = start(deps, &context).await?;

    let replayed_result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "get_in_spawned_task_after_return",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(replayed_result, "spawned");

    executor.check_oplog_is_queryable(&worker_id).await?;

    drop(executor);
    http_server.abort();

    Ok(())
}

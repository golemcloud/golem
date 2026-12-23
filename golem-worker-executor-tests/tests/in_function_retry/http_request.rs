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
use anyhow::Context as _;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretRevision, CanonicalAgentSecretPath,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::payload::types::SerializableP3HttpRequestBodyFrame;
use golem_common::model::oplog::payload::{HostRequest, HostRequestP3HttpClientRequestBodyFrame};
use golem_common::model::oplog::{
    HostStreamKind, OplogErrorKind, OplogIndex, PublicAgentInvocation, PublicOplogEntry,
};
use golem_common::model::{AgentStatus, IdempotencyKey, OwnedAgentId, RetryConfig};
use golem_common::model::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};
use golem_common::schema::FromSchema;
use golem_common::serialization::deserialize;
use golem_common::{agent_id, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::AgentDeploymentDetails;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::storage::blob::{
    BlobMetadata, BlobMissingError, BlobRangeStream, BlobStorage, BlobStorageBackend,
    BlobStorageNamespace, ExistsResult, ListedBlob, NormalizedBlobPath, PutIfAbsent,
};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::environment_state::EnvironmentStateService;
use golem_worker_executor_test_utils::agent_deployments_service::ConfiguredRetryPoliciesEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::Instrument;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

use super::count_oplog_errors_containing;
use super::http_servers::{
    start_gated_partial_response_http_server, start_open_upload_retry_http_server,
    start_open_upload_retry_http_server_with_truncated_response, start_predicate_http_server,
    start_status_code_retry_http_server, start_withheld_status_retry_http_server,
};

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn p3_response_retry_refuses_open_upload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    response_retry_refuses_open_upload(last_unique_id, deps, http_tests, false).await
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn p3_response_retry_refuses_open_upload_with_late_body_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    response_retry_refuses_open_upload(last_unique_id, deps, http_tests, true).await
}

async fn response_retry_refuses_open_upload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    late_upload_error: bool,
) -> anyhow::Result<()> {
    let server = start_open_upload_retry_http_server_with_truncated_response(
        vec![Some(503), Some(200), Some(200)],
        Some(2),
    )
    .await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.retry = RetryConfig {
                    max_attempts: 2,
                    min_delay: Duration::ZERO,
                    max_delay: Duration::ZERO,
                    multiplier: 1.0,
                    max_jitter_factor: None,
                };
                config.oplog.max_operations_before_commit = 0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_id!("HttpClient4");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), server.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &agent_id,
        "put_with_p3_status_retry_and_response_failure",
        data_value!(late_upload_error),
    );
    tokio::pin!(invocation);
    let result = tokio::time::timeout(Duration::from_secs(10), &mut invocation).await;
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker_id, "in-function retry").await?,
        2,
        "both the status retry and the response-read retry must be selected"
    );
    let result = result
        .expect("response resend waited for upload EOF while the guest awaited the response")?
        .into_typed::<String>()?;
    assert!(
        result.starts_with("response-read=Err(ErrorCode::HttpResponseIncomplete)"),
        "{result}"
    );
    assert!(result.contains("transmit=Err("), "{result}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "an open upload must not be resent for response recovery"
    );
    let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
    assert!(requests.iter().all(|request| {
        request.idempotency_key.as_ref() == Some(key) && request.body == b"hello"
    }));
    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn p3_status_retry_completes_with_request_writer_open_until_response(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut server = start_open_upload_retry_http_server(vec![Some(503), Some(200)]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_id!("HttpClient4");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), server.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &agent_id,
        "put_with_p3_body_continued_after_response_head",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        biased;
        event = server.accepted() => assert_eq!(event?, 1),
        result = &mut invocation => panic!("invocation completed before early 503: {result:?}"),
    }
    let result = tokio::time::timeout(Duration::from_secs(10), &mut invocation)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "status retry waited for a writer that awaits the response; peer sent {} responses",
                server.requests.lock().unwrap().len()
            )
        })?
        .into_typed::<String>()?;
    assert_eq!(result, "200 retry-ok transmit=Ok(())");
    {
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
        assert!(!key.is_empty());
        for request in requests.iter() {
            assert_eq!(request.idempotency_key.as_ref(), Some(key));
            assert_eq!(request.request_line, "PUT /early-response HTTP/1.1");
        }
        assert_eq!(requests[0].body, b"hello");
        assert_eq!(requests[1].body, b"hello-continued");
    }
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker_id, "in-function retry").await?,
        1
    );
    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn p3_status_retry_keeps_ephemeral_request_writer_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = start_open_upload_retry_http_server(vec![Some(503), Some(200)]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_id!("EphemeralHttpClient4");
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "put_with_p3_body_continued_after_response_head",
            data_value!(server.port),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "200 retry-ok transmit=Ok(())");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
    assert!(
        requests
            .iter()
            .all(|request| request.idempotency_key.as_ref() == Some(key))
    );
    assert_eq!(requests[0].body, b"hello");
    assert_eq!(requests[1].body, b"hello-continued");
    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn p3_status_retry_exhausts_with_request_writer_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = start_open_upload_retry_http_server(vec![Some(503); 3]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_id!("HttpClient4");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), server.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "put_with_p3_status_retry_body_open_until_response_read",
            data_value!(0u64),
        )
        .await?
        .into_typed::<String>()?;
    assert!(result.starts_with("503 retry-ok transmit="), "{result}");
    assert_eq!(server.requests.lock().unwrap().len(), 3);
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker_id, "in-function retry").await?,
        2
    );
    Ok(())
}

#[test]
#[timeout("90s")]
#[tracing::instrument]
async fn p3_status_retry_preserves_open_writer_budget_after_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut server =
        start_open_upload_retry_http_server(vec![Some(503), None, Some(503), Some(503)]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_id!("HttpClient4");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), server.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let method = "put_with_p3_status_retry_body_open_until_response_read";
    executor
        .invoke_agent_with_key(&component, &agent_id, &key, method, data_value!(0u64))
        .await?;
    assert_eq!(server.accepted().await?, 1);
    assert_eq!(server.accepted().await?, 2);
    let before_crash = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let retry = before_crash.iter().find(|entry| matches!(
        &entry.entry, PublicOplogEntry::Error(params) if params.error.contains("in-function retry")
    )).expect("the second attempt must follow a recorded retry").clone();

    executor.simulated_crash(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, method, data_value!(0u64))
        .await?
        .into_typed::<String>()?;
    assert!(result.starts_with("503 retry-ok transmit="), "{result}");
    assert_eq!(server.requests.lock().unwrap().len(), 4);
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker_id, "in-function retry").await?,
        2,
        "repair must neither reset nor charge the first retry again"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(oplog.contains(&retry));
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::Start(params) if params.function_name == "http::client::send"
    )).count(), 1);
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.idempotency_key == key)
    )).count(), 1);
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::AgentInvocationFinished(params)
            if params.method_name.as_ref().is_some_and(|name| name.replace('-', "_") == method)
    )).count(), 1);

    executor.simulated_crash(&worker_id).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "stored_full_response", data_value!(),)
            .await?
            .into_typed::<String>()?,
        "none"
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4, "completed history must replay offline");
    let http_key = requests[0].idempotency_key.as_ref().expect("HTTP key");
    assert!(!http_key.is_empty());
    assert!(requests.iter().all(|request| {
        request.idempotency_key.as_ref() == Some(http_key) && request.body == b"hello"
    }));
    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn p3_status_retry_open_writer_backoff_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut server = start_open_upload_retry_http_server(vec![Some(503), Some(200)]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.max_in_function_retry_delay = Duration::from_secs(10);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_id!("HttpClient4");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), server.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let key = IdempotencyKey::fresh();
    let method = "put_with_p3_status_retry_body_open_until_response_read";
    executor
        .invoke_agent_with_key(&component, &agent_id, &key, method, data_value!(10000u64))
        .await?;
    assert_eq!(server.accepted().await?, 1);
    // The committed retry decision establishes that the early response was rejected.
    let before_interrupt = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            if oplog.iter().any(|entry| matches!(
                &entry.entry, PublicOplogEntry::Error(params) if params.error.contains("in-function retry")
            )) {
                break anyhow::Ok(oplog);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await??;
    let send_start = before_interrupt
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "http::client::send" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("HTTP send Start");
    tokio::time::timeout(Duration::from_secs(2), executor.interrupt(&worker_id)).await??;
    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, Duration::from_secs(2))
        .await?;
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    let interrupted = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !interrupted.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::End(params) if params.start_index == send_start
        ) || matches!(
            &entry.entry,
            PublicOplogEntry::Cancelled(params) if params.start_index == send_start
        )),
        "interruption must leave the send incomplete"
    );

    executor.resume(&worker_id, false).await?;
    let result = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, method, data_value!(10000u64))
        .await?
        .into_typed::<String>()?;
    assert!(result.starts_with("200 retry-ok transmit="), "{result}");
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker_id, "in-function retry").await?,
        1
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params) if params.function_name == "http::client::send" =>
                    Some(entry.oplog_index),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![send_start]
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].idempotency_key, requests[1].idempotency_key);
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn status_delay_fallback_keeps_selected_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let attempts = attempts.clone();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.windows(9).any(|bytes| bytes == b"test-body") {
                    let mut buffer = [0; 4096];
                    let read = stream.read(&mut buffer).await?;
                    anyhow::ensure!(read != 0, "request closed before its body");
                    request.extend_from_slice(&buffer[..read]);
                }
                let status = if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    503
                } else {
                    200
                };
                stream.write_all(format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                ).as_bytes()).await?;
            }
            Ok::<(), anyhow::Error>(())
        }
        .in_current_span()
    }));
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.max_in_function_retry_delay = Duration::ZERO
            })),
            retry_policies: Some(vec![
                NamedRetryPolicy {
                    name: "uri-without-budget".into(),
                    priority: 30,
                    predicate: Predicate::PropEq {
                        property: "noun-uri".into(),
                        value: PredicateValue::Text(format!("http://localhost:{port}/")),
                    },
                    policy: RetryPolicy::CountBox {
                        max_retries: 0,
                        inner: Box::new(RetryPolicy::Immediate),
                    },
                },
                NamedRetryPolicy {
                    name: "status-with-budget".into(),
                    priority: 20,
                    predicate: Predicate::PropEq {
                        property: "status-code".into(),
                        value: PredicateValue::Integer(503),
                    },
                    policy: RetryPolicy::CountBox {
                        max_retries: 1,
                        inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(50))),
                    },
                },
            ]),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(&component, &name, "p3_terminal_post", data_value!()),
    )
    .await??;
    assert_eq!(result.into_typed::<String>()?, "200 ok");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        executor
            .get_oplog(&worker, OplogIndex::INITIAL)
            .await?
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        1
    );
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn status_body_error_trap_keeps_transport_budget(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let policies = Arc::new(GatedRetryPolicies {
        inner: ConfiguredRetryPoliciesEnvironmentStateService {
            policies: vec![
                NamedRetryPolicy {
                    name: "status-body-error".into(),
                    priority: 20,
                    predicate: Predicate::PropEq {
                        property: "status-code".into(),
                        value: PredicateValue::Integer(503),
                    },
                    policy: RetryPolicy::CountBox {
                        max_retries: 1,
                        inner: Box::new(RetryPolicy::Immediate),
                    },
                },
                NamedRetryPolicy {
                    name: "transport-body-error".into(),
                    priority: 10,
                    predicate: Predicate::True,
                    policy: RetryPolicy::CountBox {
                        max_retries: 1,
                        inner: Box::new(RetryPolicy::Immediate),
                    },
                },
            ],
        },
        armed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio_util::sync::CancellationToken::new(),
    });
    let _release_policy = policies.release.clone().drop_guard();
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let (gate, pending_gate) = tokio::sync::oneshot::channel();
    let server_policies = policies.clone();
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
        async move {
            let mut gate = Some(gate);
            let mut uploads = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let mut buffer = [0; 4096];
                    let read = stream.read(&mut buffer).await?;
                    anyhow::ensure!(read != 0, "request closed before its headers");
                    request.extend_from_slice(&buffer[..read]);
                }
                if request.starts_with(b"GET /release-body-error ") {
                    gate.take().unwrap().send(stream).unwrap();
                } else {
                    while !request.windows(5).any(|bytes| bytes == b"hello") {
                        let mut buffer = [0; 4096];
                        let read = stream.read(&mut buffer).await?;
                        anyhow::ensure!(read != 0, "request closed before its body prefix");
                        request.extend_from_slice(&buffer[..read]);
                    }
                    server_policies.armed.store(true, Ordering::SeqCst);
                    stream
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 1\r\n\r\n")
                        .await?;
                    uploads.push(stream);
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .in_current_span(),
    ));
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            environment_state_service: Some(policies.clone()),
            configure: Some(Arc::new(|config| {
                config.oplog.max_operations_before_commit = 0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &name,
        "post_with_gated_body_error",
        data_value!(),
    );
    let release_body_error = async {
        let mut stream = pending_gate.await?;
        policies.entered.notified().await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        // The response has selected the status path, but policy resolution holds
        // retry preparation until the original reader records the guest error.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                if oplog.iter().any(|entry| match &entry.entry {
                    PublicOplogEntry::HostStreamFrame(frame)
                        if frame.kind == HostStreamKind::P3HttpRequestBody =>
                    {
                        matches!(
                            HostRequestP3HttpClientRequestBodyFrame::from_value(
                                frame.payload.value()
                            )
                            .unwrap()
                            .frame,
                            SerializableP3HttpRequestBodyFrame::Error(_)
                        )
                    }
                    _ => false,
                }) {
                    break Ok::<(), anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("guest body error was not recorded before retry preparation")??;
        policies.release.cancel();
        Ok::<(), anyhow::Error>(())
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::try_join!(invocation, release_body_error)
    })
    .await??;
    let result = result.into_typed::<String>()?;
    assert!(result.starts_with("send=Err("), "{result}");
    assert!(result.contains("transmit=Err("), "{result}");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        2,
        "the status retry must not spend the transport policy's retry"
    );
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn mixed_failure_policies_do_not_share_spent_budget(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_mixed_failure_policy_budgets(last_unique_id, deps, http_tests, false, false).await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn mixed_failure_policies_do_not_reset_spent_budget(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_mixed_failure_policy_budgets(last_unique_id, deps, http_tests, true, false).await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn mixed_failure_transport_budget_stays_spent_after_status_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_mixed_failure_policy_budgets(last_unique_id, deps, http_tests, true, true).await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn mixed_failure_loop_interrupts_and_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let attempts = attempts.clone();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.windows(9).any(|bytes| bytes == b"test-body") {
                    let mut buffer = [0; 4096];
                    let read = stream.read(&mut buffer).await.unwrap();
                    assert_ne!(read, 0, "request closed before its body");
                    request.extend_from_slice(&buffer[..read]);
                }
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let _ = requests.send(attempt);
                if attempt == 1 {
                    continue;
                }
                if attempt == 2 {
                    assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
                    continue;
                }
                let status = if attempt < 4 { 503 } else { 200 };
                stream.write_all(format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                ).as_bytes()).await.unwrap();
            }
        }
        .in_current_span()
    }));
    let context = TestContext::new(last_unique_id);
    let retry_policies = vec![
        NamedRetryPolicy {
            name: "status-loop".into(),
            priority: 20,
            predicate: Predicate::PropEq {
                property: "status-code".into(),
                value: PredicateValue::Integer(503),
            },
            policy: RetryPolicy::FilteredOn {
                predicate: Predicate::True,
                inner: Box::new(RetryPolicy::CountBox {
                    max_retries: 1,
                    inner: Box::new(RetryPolicy::Immediate),
                }),
            },
        },
        NamedRetryPolicy {
            name: "transport-loop".into(),
            priority: 10,
            predicate: Predicate::True,
            policy: RetryPolicy::CountBox {
                max_retries: 1,
                inner: Box::new(RetryPolicy::Immediate),
            },
        },
    ];
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(retry_policies.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker);
    let key = IdempotencyKey::fresh();
    {
        let invocation = executor.invoke_and_await_agent_with_key(
            &component,
            &name,
            &key,
            "p3_terminal_post",
            data_value!(),
        );
        tokio::pin!(invocation);
        let gate = async {
            for attempt in 0..3 {
                assert_eq!(received.recv().await, Some(attempt));
            }
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(10), gate) => result?,
            result = &mut invocation => panic!("loop completed before its held request: {result:?}"),
        }
        assert_eq!(
            executor
                .get_oplog(&worker, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Error(_)))
                .count(),
            2
        );
        tokio::time::timeout(Duration::from_secs(2), executor.interrupt(&worker)).await??;
        let error = tokio::time::timeout(Duration::from_secs(2), &mut invocation)
            .await?
            .expect_err("interruption must stop the pending send");
        assert!(error.to_string().contains("Interrupted via the Golem API"));
    }
    executor
        .wait_for_status(&worker, AgentStatus::Interrupted, Duration::from_secs(2))
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    drop(executor);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(retry_policies),
            ..Default::default()
        },
    )
    .await?;
    executor.resume(&worker, false).await?;
    let result = executor
        .invoke_and_await_agent_with_key(&component, &name, &key, "p3_terminal_post", data_value!())
        .await?;
    assert_eq!(result.into_typed::<String>()?, "200 ok");
    assert_eq!(attempts.load(Ordering::SeqCst), 5);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        3
    );
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.idempotency_key == key)
    )).count(), 1);
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::AgentInvocationFinished(params)
            if params.method_name.as_ref().is_some_and(|name| name.replace('-', "_") == "p3_terminal_post")
    )).count(), 1);
    for entry in &oplog {
        if matches!(&entry.entry, PublicOplogEntry::Start(_)) {
            assert!(oplog.iter().any(|terminal| matches!(
                &terminal.entry, PublicOplogEntry::End(end) if end.start_index == entry.oplog_index
            )));
        }
    }
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

async fn check_mixed_failure_policy_budgets(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    different_shapes: bool,
    transport_first: bool,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let attempts = attempts.clone();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.windows(9).any(|bytes| bytes == b"test-body") {
                    let mut buffer = [0; 4096];
                    let read = stream.read(&mut buffer).await.unwrap();
                    assert_ne!(read, 0, "request closed before its body");
                    request.extend_from_slice(&buffer[..read]);
                }
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let _ = requests.send(attempt);
                if attempt % 2 == usize::from(transport_first) {
                    let status = if !different_shapes && attempt > 0 {
                        200
                    } else {
                        503
                    };
                    stream.write_all(format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    ).as_bytes()).await.unwrap();
                }
            }
        }
        .in_current_span()
    }));
    let status_predicate = Predicate::PropEq {
        property: "status-code".into(),
        value: PredicateValue::Integer(503),
    };
    let bounded = RetryPolicy::CountBox {
        max_retries: 1,
        inner: Box::new(RetryPolicy::Immediate),
    };
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(vec![
                NamedRetryPolicy {
                    name: "status-budget".into(),
                    priority: 20,
                    predicate: status_predicate.clone(),
                    policy: if different_shapes {
                        RetryPolicy::FilteredOn {
                            predicate: status_predicate,
                            inner: Box::new(bounded.clone()),
                        }
                    } else {
                        bounded.clone()
                    },
                },
                NamedRetryPolicy {
                    name: "transport-budget".into(),
                    priority: 10,
                    predicate: Predicate::True,
                    policy: bounded,
                },
            ]),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation =
        executor.invoke_and_await_agent(&component, &name, "p3_terminal_post", data_value!());
    tokio::pin!(invocation);
    let too_many = async {
        while let Some(attempt) = received.recv().await {
            assert!(attempt < 3, "a spent policy budget was reset");
        }
        futures::future::pending::<()>().await;
    };
    let result = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(10), &mut invocation) => result?,
        () = too_many => unreachable!(),
    };
    if transport_first {
        assert!(
            result
                .expect_err("the exhausted transport failure must reach the guest")
                .to_string()
                .contains("Request failed: ErrorCode::HttpProtocolError")
        );
    } else {
        assert_eq!(
            result?.into_typed::<String>()?,
            if different_shapes { "503 ok" } else { "200 ok" }
        );
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        2
    );
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn observational_status_give_up_keeps_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for status_policy in [false, true] {
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
        let port = listener.local_addr()?.port();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let (errors, mut received) = tokio::sync::mpsc::unbounded_channel();
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
            let connections = connections.clone();
            let requests = requests.clone();
            async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    connections.fetch_add(1, Ordering::SeqCst);
                    let result: anyhow::Result<()> = async {
                        loop {
                            let mut request = Vec::new();
                            while !request.windows(9).any(|bytes| bytes == b"test-body") {
                                let mut buffer = [0; 4096];
                                let read = stream.read(&mut buffer).await?;
                                if read == 0 && request.is_empty() {
                                    return Ok(());
                                }
                                anyhow::ensure!(read != 0, "request closed before its body");
                                request.extend_from_slice(&buffer[..read]);
                            }
                            requests.fetch_add(1, Ordering::SeqCst);
                            stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                                .await?;
                        }
                    }
                    .await;
                    if let Err(error) = result {
                        let _ = errors.send(error);
                    }
                }
            }
            .in_current_span()
        }));
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                retry_policies: Some(if status_policy {
                    vec![NamedRetryPolicy {
                        name: "only-503".into(),
                        priority: 20,
                        predicate: Predicate::PropEq {
                            property: "error-type".into(),
                            value: PredicateValue::Text("http-status".into()),
                        },
                        policy: RetryPolicy::FilteredOn {
                            predicate: Predicate::PropEq {
                                property: "status-code".into(),
                                value: PredicateValue::Integer(503),
                            },
                            inner: Box::new(RetryPolicy::Immediate),
                        },
                    }]
                } else {
                    Vec::new()
                }),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = agent_id!("HttpClient4");
        let worker = executor
            .start_agent_with(
                &component.id,
                name.clone(),
                HashMap::from([("PORT".into(), port.to_string())]),
                Vec::new(),
            )
            .await?;
        for _ in 0..2 {
            let result = executor
                .invoke_and_await_agent(
                    &component,
                    &name,
                    "p3_terminal_post_in_custom_operation",
                    data_value!(),
                )
                .await?;
            assert_eq!(result.into_typed::<String>()?, "200 ok");
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "status_policy={status_policy}"
        );
        assert!(received.try_recv().is_err(), "the HTTP peer failed");
        executor.check_oplog_is_queryable(&worker).await?;
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn response_body_retry_keeps_agent_type(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let (port, mut requests, connections, ready, release) =
        start_gated_partial_response_http_server(1, b"hi".to_vec(), 206).await;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(vec![
                NamedRetryPolicy {
                    name: "agent-body-read".into(),
                    priority: 20,
                    predicate: Predicate::True,
                    policy: RetryPolicy::FilteredOn {
                        predicate: Predicate::PropEq {
                            property: "agent-type".into(),
                            value: PredicateValue::Text("HttpClient4".into()),
                        },
                        inner: Box::new(RetryPolicy::CountBox {
                            max_retries: 1,
                            inner: Box::new(RetryPolicy::Immediate),
                        }),
                    },
                },
                NamedRetryPolicy {
                    name: "no-body-read-retry".into(),
                    priority: 10,
                    predicate: Predicate::True,
                    policy: RetryPolicy::Never,
                },
            ]),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &name,
        "get_and_read_body_chunked",
        data_value!(),
    );
    tokio::pin!(invocation);
    let gate = async {
        assert_eq!(requests.recv().await, Some(None));
        assert_eq!(requests.recv().await, Some(Some(1)));
        ready.notified().await;
        release.notify_one();
    };
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(10), gate) => result?,
        result = &mut invocation => panic!("body read finished without its agent-type-filtered resume retry: {result:?}"),
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), invocation)
            .await??
            .into_typed::<String>()?,
        "200 hi"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        1
    );
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn response_body_retry_backoff_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const BACKOFF: Duration = Duration::from_secs(30);
    const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);
    let (port, _requests, connections, _ready, _release) =
        start_gated_partial_response_http_server(1, b"hi".to_vec(), 206).await;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.max_in_function_retry_delay = BACKOFF
            })),
            retry_policies: Some(vec![NamedRetryPolicy {
                name: "body-read-backoff".into(),
                priority: 20,
                predicate: Predicate::True,
                policy: RetryPolicy::CountBox {
                    max_retries: 1,
                    inner: Box::new(RetryPolicy::Periodic(BACKOFF)),
                },
            }]),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &name,
        "get_and_read_body_chunked",
        data_value!(),
    );
    tokio::pin!(invocation);
    let retry = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if count_oplog_errors_containing(&executor, &worker, "in-function retry").await? == 1 {
                break Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    });
    tokio::select! {
        result = retry => result.context("waiting for the response-body backoff")??,
        result = &mut invocation => panic!("body read finished before backoff: {result:?}"),
    }
    tokio::time::timeout(INTERRUPT_TIMEOUT, executor.interrupt(&worker)).await??;
    assert!(
        tokio::time::timeout(INTERRUPT_TIMEOUT, &mut invocation)
            .await?
            .is_err(),
        "an interrupt must stop the response-body backoff"
    );
    executor
        .wait_for_status(&worker, AgentStatus::Interrupted, INTERRUPT_TIMEOUT)
        .await?;
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn status_retry_selects_agent_type_before_stepping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (body_filter, observational) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let (port, requests, mut errors, _server) = start_predicate_http_server(Some(503)).await?;
        let predicate = Predicate::And(
            Box::new(Predicate::PropEq {
                property: "status-code".into(),
                value: PredicateValue::Integer(503),
            }),
            Box::new(Predicate::PropEq {
                property: "agent-type".into(),
                value: PredicateValue::Text("HttpClient4".into()),
            }),
        );
        let budget = RetryPolicy::CountBox {
            max_retries: 1,
            inner: Box::new(RetryPolicy::Immediate),
        };
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                retry_policies: Some(vec![NamedRetryPolicy {
                    name: "agent-status".into(),
                    priority: 20,
                    predicate: if body_filter {
                        Predicate::True
                    } else {
                        predicate.clone()
                    },
                    policy: if body_filter {
                        RetryPolicy::FilteredOn {
                            predicate,
                            inner: Box::new(budget),
                        }
                    } else {
                        budget
                    },
                }]),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = agent_id!("HttpClient4");
        let worker = executor
            .start_agent_with(
                &component.id,
                name.clone(),
                HashMap::from([("PORT".into(), port.to_string())]),
                Vec::new(),
            )
            .await?;

        let result = executor
            .invoke_and_await_agent(
                &component,
                &name,
                if observational {
                    "p3_terminal_post_in_custom_operation"
                } else {
                    "p3_terminal_post"
                },
                data_value!(),
            )
            .await?;

        assert_eq!(result.into_typed::<String>()?, "503 stop");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "agent-type must be present before selection: body_filter={body_filter}, observational={observational}"
        );
        assert!(errors.try_recv().is_err(), "the HTTP peer failed");
        executor.check_oplog_is_queryable(&worker).await?;
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn observational_status_retry_keeps_selected_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (status, expected_requests, invalid_filter, agent_filter) in [
        (200, 1, false, false),
        (404, 1, false, false),
        (503, 2, false, false),
        (503, 1, true, false),
        (503, 2, false, true),
        (503, 1, true, true),
    ] {
        let (port, requests, mut errors, _server) =
            start_predicate_http_server(Some(status)).await?;
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                retry_policies: Some(vec![
                    NamedRetryPolicy {
                        name: "observed-status".into(),
                        priority: 20,
                        predicate: Predicate::PropEq {
                            property: "error-type".into(),
                            value: PredicateValue::Text("http-status".into()),
                        },
                        policy: if agent_filter {
                            RetryPolicy::Union(
                                Box::new(RetryPolicy::FilteredOn {
                                    predicate: Predicate::PropEq {
                                        property: "agent-type".into(),
                                        value: if invalid_filter {
                                            PredicateValue::Boolean(true)
                                        } else {
                                            PredicateValue::Text("HttpClient4".into())
                                        },
                                    },
                                    inner: Box::new(RetryPolicy::CountBox {
                                        max_retries: 1,
                                        inner: Box::new(RetryPolicy::Immediate),
                                    }),
                                }),
                                Box::new(RetryPolicy::FilteredOn {
                                    predicate: Predicate::PropEq {
                                        property: "status-code".into(),
                                        value: PredicateValue::Integer(503),
                                    },
                                    inner: Box::new(RetryPolicy::Never),
                                }),
                            )
                        } else if invalid_filter {
                            RetryPolicy::Union(
                                Box::new(RetryPolicy::Immediate),
                                Box::new(RetryPolicy::FilteredOn {
                                    predicate: Predicate::PropEq {
                                        property: "status-code".into(),
                                        value: PredicateValue::Boolean(true),
                                    },
                                    inner: Box::new(RetryPolicy::Immediate),
                                }),
                            )
                        } else {
                            RetryPolicy::FilteredOn {
                                predicate: Predicate::PropEq {
                                    property: "status-code".into(),
                                    value: PredicateValue::Integer(503),
                                },
                                inner: Box::new(RetryPolicy::CountBox {
                                    max_retries: 1,
                                    inner: Box::new(RetryPolicy::Immediate),
                                }),
                            }
                        },
                    },
                    NamedRetryPolicy {
                        name: "retrying-default".into(),
                        priority: 0,
                        predicate: Predicate::True,
                        policy: RetryPolicy::CountBox {
                            max_retries: 3,
                            inner: Box::new(RetryPolicy::Immediate),
                        },
                    },
                ]),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = agent_id!("HttpClient4");
        let worker = executor
            .start_agent_with(
                &component.id,
                name.clone(),
                HashMap::from([("PORT".into(), port.to_string())]),
                Vec::new(),
            )
            .await?;
        let result = executor
            .invoke_and_await_agent(
                &component,
                &name,
                "p3_terminal_post_in_custom_operation",
                data_value!(),
            )
            .await?;
        assert_eq!(result.into_typed::<String>()?, format!("{status} stop"));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            expected_requests,
            "status {status} must keep the selected status policy"
        );
        assert!(errors.try_recv().is_err(), "the HTTP peer failed");
        executor.check_oplog_is_queryable(&worker).await?;
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn transport_retry_recovers_with_request_writer_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (ephemeral, delay) in [
        (false, Duration::ZERO),
        (true, Duration::ZERO),
        (false, Duration::from_secs(3)),
    ] {
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
        let port = listener.local_addr()?.port();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_at = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (errors, mut received) = tokio::sync::mpsc::unbounded_channel();
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
            let attempts = attempts.clone();
            let attempts_at = attempts_at.clone();
            async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    let result: anyhow::Result<()> = async {
                    let mut request = Vec::new();
                    while !request.windows(5).any(|bytes| bytes == b"hello") {
                        let mut buffer = [0; 1024];
                        let read = stream.read(&mut buffer).await?;
                        anyhow::ensure!(read != 0, "upload closed before its first chunk");
                        request.extend_from_slice(&buffer[..read]);
                    }
                    attempts_at.lock().unwrap().push(std::time::Instant::now());
                    if attempt != 0 {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await?;
                    }
                    Ok(())
                }.await;
                    if let Err(error) = result {
                        let _ = errors.send(error);
                    }
                }
            }
            .in_current_span()
        }));
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                retry_policies: Some(vec![NamedRetryPolicy {
                    name: "one-transport-retry".into(),
                    priority: 20,
                    predicate: Predicate::True,
                    policy: RetryPolicy::CountBox {
                        max_retries: 1,
                        inner: Box::new(RetryPolicy::Periodic(delay)),
                    },
                }]),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = if ephemeral {
            agent_id!("EphemeralHttpClient4")
        } else {
            agent_id!("HttpClient4")
        };
        let worker = if ephemeral {
            None
        } else {
            Some(
                executor
                    .start_agent_with(
                        &component.id,
                        name.clone(),
                        HashMap::from([("PORT".into(), port.to_string())]),
                        Vec::new(),
                    )
                    .await?,
            )
        };
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            executor.invoke_and_await_agent(
                &component,
                &name,
                "put_with_p3_body_open_until_response_read",
                if ephemeral {
                    data_value!(port)
                } else {
                    data_value!()
                },
            ),
        )
        .await??;
        assert!(
            result
                .into_typed::<String>()?
                .starts_with("200 ok transmit=")
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(received.try_recv().is_err(), "the HTTP peer failed");
        let elapsed = {
            let attempts_at = attempts_at.lock().unwrap();
            attempts_at[1].duration_since(attempts_at[0])
        };
        assert!(
            elapsed >= delay,
            "retried after {elapsed:?}, before {delay:?}"
        );
        let Some(worker) = worker else { continue };
        executor
            .wait_for_status(&worker, AgentStatus::Idle, Duration::from_secs(10))
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
            1,
            "handoff to incomplete-send recovery must not charge another retry"
        );
        executor.check_oplog_is_queryable(&worker).await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn transport_retry_fallback_gives_up_when_status_policy_is_missing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_transport_retry_policy(
        last_unique_id,
        deps,
        http_tests,
        false,
        0,
        NamedRetryPolicy {
            name: "http-busy".into(),
            priority: 20,
            predicate: Predicate::PropEq {
                property: "status-code".into(),
                value: PredicateValue::Integer(503),
            },
            policy: RetryPolicy::Immediate,
        },
    )
    .await
}

#[test]
#[tracing::instrument]
async fn transport_retry_matches_compound_body_filter(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_transport_retry_policy(
        last_unique_id,
        deps,
        http_tests,
        true,
        0,
        NamedRetryPolicy {
            name: "post-or-busy".into(),
            priority: 20,
            predicate: Predicate::True,
            policy: RetryPolicy::FilteredOn {
                predicate: Predicate::Or(
                    Box::new(Predicate::PropEq {
                        property: "status-code".into(),
                        value: PredicateValue::Integer(503),
                    }),
                    Box::new(Predicate::PropEq {
                        property: "verb".into(),
                        value: PredicateValue::Text("POST".into()),
                    }),
                ),
                inner: Box::new(RetryPolicy::CountBox {
                    max_retries: 1,
                    inner: Box::new(RetryPolicy::Immediate),
                }),
            },
        },
    )
    .await
}

#[test]
#[tracing::instrument]
async fn transport_retry_short_circuits_matching_or(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_transport_retry_policy(
        last_unique_id,
        deps,
        http_tests,
        true,
        1,
        NamedRetryPolicy {
            name: "post".into(),
            priority: 20,
            predicate: Predicate::Or(
                Box::new(Predicate::PropEq {
                    property: "verb".into(),
                    value: PredicateValue::Text("POST".into()),
                }),
                Box::new(Predicate::PropEq {
                    property: "verb".into(),
                    value: PredicateValue::Integer(123),
                }),
            ),
            policy: RetryPolicy::CountBox {
                max_retries: 1,
                inner: Box::new(RetryPolicy::Immediate),
            },
        },
    )
    .await
}

#[test]
#[tracing::instrument]
async fn transport_retry_short_circuits_nonmatching_and(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_transport_retry_policy(
        last_unique_id,
        deps,
        http_tests,
        true,
        1,
        NamedRetryPolicy {
            name: "not-post".into(),
            priority: 20,
            predicate: Predicate::And(
                Box::new(Predicate::PropEq {
                    property: "verb".into(),
                    value: PredicateValue::Text("GET".into()),
                }),
                Box::new(Predicate::PropEq {
                    property: "verb".into(),
                    value: PredicateValue::Integer(123),
                }),
            ),
            policy: RetryPolicy::Never,
        },
    )
    .await
}

#[test]
#[tracing::instrument]
async fn transport_zero_count_budget_does_not_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for max_retries in [0, 1] {
        check_transport_retry_policy(
            last_unique_id,
            deps,
            http_tests,
            max_retries != 0,
            1,
            NamedRetryPolicy {
                name: "zero-budget".into(),
                priority: 20,
                predicate: Predicate::True,
                policy: RetryPolicy::CountBox {
                    max_retries,
                    inner: Box::new(RetryPolicy::FilteredOn {
                        predicate: Predicate::PropEq {
                            property: "status-code".into(),
                            value: PredicateValue::Integer(503),
                        },
                        inner: Box::new(RetryPolicy::Immediate),
                    }),
                },
            },
        )
        .await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn transport_zero_time_budget_does_not_retry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for limit in [Duration::ZERO, Duration::from_nanos(1)] {
        check_transport_retry_policy(
            last_unique_id,
            deps,
            http_tests,
            !limit.is_zero(),
            1,
            NamedRetryPolicy {
                name: "zero-budget".into(),
                priority: 20,
                predicate: Predicate::True,
                policy: RetryPolicy::TimeBox {
                    limit,
                    inner: Box::new(RetryPolicy::FilteredOn {
                        predicate: Predicate::PropEq {
                            property: "status-code".into(),
                            value: PredicateValue::Integer(503),
                        },
                        inner: Box::new(RetryPolicy::Immediate),
                    }),
                },
            },
        )
        .await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn transport_body_filter_distinguishes_missing_from_nonmatching(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (property, value, expect_retry) in [
        ("status-code", PredicateValue::Integer(503), true),
        (
            "error-type",
            PredicateValue::Text("http-status".into()),
            false,
        ),
    ] {
        check_transport_retry_policy(
            last_unique_id,
            deps,
            http_tests,
            expect_retry,
            1,
            NamedRetryPolicy {
                name: "response-only".into(),
                priority: 20,
                predicate: Predicate::True,
                policy: RetryPolicy::FilteredOn {
                    predicate: Predicate::PropEq {
                        property: property.into(),
                        value,
                    },
                    inner: Box::new(RetryPolicy::Immediate),
                },
            },
        )
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn transport_retry_body_drain_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_transport_retry_body(last_unique_id, deps, http_tests, DrainStop::Interrupt).await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn transport_retry_backoff_after_body_end_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_retry_backoff_interrupt(last_unique_id, deps, http_tests, None).await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn status_retry_backoff_after_body_end_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_retry_backoff_interrupt(last_unique_id, deps, http_tests, Some(503)).await
}

async fn check_retry_backoff_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    status: Option<u16>,
) -> anyhow::Result<()> {
    const BACKOFF: Duration = Duration::from_secs(30);
    const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);
    let (port, attempts, mut errors, _server) = start_predicate_http_server(status).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.max_in_function_retry_delay = BACKOFF
            })),
            retry_policies: Some(vec![NamedRetryPolicy {
                name: "http-backoff".into(),
                priority: 20,
                predicate: if status.is_some() {
                    Predicate::PropExists("status-code".into())
                } else {
                    Predicate::True
                },
                policy: RetryPolicy::CountBox {
                    max_retries: 1,
                    inner: Box::new(RetryPolicy::Periodic(BACKOFF)),
                },
            }]),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation =
        executor.invoke_and_await_agent(&component, &name, "p3_terminal_post", data_value!());
    tokio::pin!(invocation);
    let retry = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if count_oplog_errors_containing(&executor, &worker, "in-function retry").await? == 1 {
                break Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    });
    tokio::select! {
        result = retry => result.context("waiting for the HTTP backoff")??,
        result = &mut invocation => panic!("send finished before backoff: {result:?}"),
    }

    tokio::time::timeout(INTERRUPT_TIMEOUT, executor.interrupt(&worker)).await??;
    assert!(
        tokio::time::timeout(INTERRUPT_TIMEOUT, &mut invocation)
            .await?
            .is_err(),
        "an interrupt must stop the selected backoff, not wait for its deadline"
    );

    executor
        .wait_for_status(&worker, AgentStatus::Interrupted, INTERRUPT_TIMEOUT)
        .await?;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(errors.try_recv().is_err(), "the HTTP peer failed");
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn transport_retry_body_drain_observes_guest_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_transport_retry_body(
        last_unique_id,
        deps,
        http_tests,
        DrainStop::GuestCancellation,
    )
    .await
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn transport_retry_body_drain_preserves_recording_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_transport_retry_body(
        last_unique_id,
        deps,
        http_tests,
        DrainStop::RecordingFailure,
    )
    .await
}

enum DrainStop {
    Interrupt,
    GuestCancellation,
    RecordingFailure,
    StatusRecordingFailure,
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn status_retry_body_drain_preserves_recording_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_transport_retry_body(
        last_unique_id,
        deps,
        http_tests,
        DrainStop::StatusRecordingFailure,
    )
    .await
}

async fn stop_open_transport_retry_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    stop: DrainStop,
) -> anyhow::Result<()> {
    const INTERRUPT_BACKOFF: Duration = Duration::from_secs(30);
    let interrupt = matches!(stop, DrainStop::Interrupt);
    let guest_cancel = matches!(stop, DrainStop::GuestCancellation);
    let status_failure = matches!(stop, DrainStop::StatusRecordingFailure);
    let recording_failure = matches!(
        stop,
        DrainStop::RecordingFailure | DrainStop::StatusRecordingFailure
    );
    let upload = Arc::new(DrainUploadFailure::default());
    let _release_upload = upload.release.clone().drop_guard();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (failed, failure) = tokio::sync::oneshot::channel();
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let attempts = attempts.clone();
        async move {
            let (mut stream, _) = listener.accept().await?;
            attempts.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            while !request.windows(5).any(|bytes| bytes == b"hello") {
                let mut buffer = [0; 1024];
                let read = stream.read(&mut buffer).await?;
                anyhow::ensure!(read != 0, "upload closed before its first chunk");
                request.extend_from_slice(&buffer[..read]);
            }
            if status_failure {
                stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            }
            drop(stream);
            let _ = failed.send(());
            while let Ok((stream, _)) = listener.accept().await {
                attempts.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
            Ok::<(), anyhow::Error>(())
        }
        .in_current_span()
    }));
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                if interrupt {
                    config.max_in_function_retry_delay = INTERRUPT_BACKOFF;
                }
                if recording_failure {
                    config.oplog.max_payload_size = 0;
                    config.retry.min_delay = Duration::from_secs(60);
                    config.retry.max_delay = Duration::from_secs(60);
                }
            })),
            wrap_blob_storage: if recording_failure {
                Some(Arc::new({
                    let upload = upload.clone();
                    move |inner| {
                        Arc::new(DrainFailureStorage {
                            inner,
                            upload: upload.clone(),
                        })
                    }
                }))
            } else {
                None
            },
            retry_policies: Some(vec![NamedRetryPolicy {
                name: "open-upload".into(),
                priority: 20,
                predicate: if status_failure {
                    Predicate::PropExists("status-code".into())
                } else {
                    Predicate::True
                },
                policy: RetryPolicy::CountBox {
                    max_retries: 1,
                    inner: Box::new(if interrupt {
                        RetryPolicy::Periodic(INTERRUPT_BACKOFF)
                    } else {
                        RetryPolicy::Immediate
                    }),
                },
            }]),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let method = if guest_cancel {
        "put_with_p3_small_body_open_until_response"
    } else {
        "put_with_p3_body_open_until_response_read"
    };
    let invocation = executor.invoke_and_await_agent(&component, &name, method, data_value!());
    tokio::pin!(invocation);
    tokio::select! {
        failed = failure => failed?,
        result = &mut invocation => panic!("upload completed before transport failure: {result:?}"),
    }
    if guest_cancel {
        let result = tokio::time::timeout(Duration::from_secs(10), &mut invocation).await??;
        assert_eq!(result.into_typed::<String>()?, "timed-out-before-response");
    } else {
        let retry = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if count_oplog_errors_containing(&executor, &worker, "in-function retry").await?
                    == 1
                {
                    break Ok::<(), anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        });
        tokio::select! {
            result = retry => result.context("waiting for the inline retry decision")??,
            result = &mut invocation => panic!("upload drain completed before interruption: {result:?}"),
        }
        if recording_failure {
            tokio::time::timeout(Duration::from_secs(10), upload.entered.notified())
                .await
                .context("waiting for the body-frame upload")?;
            upload.release.cancel();
            let recovery = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if count_oplog_errors_containing(&executor, &worker, DRAIN_UPLOAD_FAILURE)
                        .await?
                        == 1
                    {
                        break Ok::<(), anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            });
            tokio::select! {
                result = recovery => result.context("waiting for the recording recovery error")??,
                result = &mut invocation => panic!("recording failure reached the guest as a transport result: {result:?}"),
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(200), &mut invocation)
                    .await
                    .is_err(),
                "recording recovery must not return a transport result to the guest"
            );
        } else {
            tokio::time::timeout(Duration::from_secs(10), executor.interrupt(&worker)).await??;
            assert!(
                tokio::time::timeout(Duration::from_secs(10), &mut invocation)
                    .await?
                    .is_err()
            );
            executor
                .wait_for_status(&worker, AgentStatus::Interrupted, Duration::from_secs(10))
                .await?;
        }
    }
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "an unfinished producer cannot be resent"
    );
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let send_start = entries
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == "http::client::send" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the send must be recorded");
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Error(_)))
            .count(),
        if recording_failure { 2 } else { 1 }
    );
    if recording_failure {
        assert!(entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Recovery)));
    }
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        1
    );
    assert_eq!(
        entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == send_start)),
        guest_cancel
    );
    assert!(!entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(end) if end.start_index == send_start)));
    assert!(!entries.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Restart(_) | PublicOplogEntry::Suspend(_)
    )));
    Ok(())
}

struct GatedRetryPolicies {
    inner: ConfiguredRetryPoliciesEnvironmentStateService,
    armed: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl EnvironmentStateService for GatedRetryPolicies {
    async fn get_agent_deployment(
        &self,
        environment_id: EnvironmentId,
        agent_type: &AgentTypeName,
    ) -> Result<Option<AgentDeploymentDetails>, WorkerExecutorError> {
        self.inner
            .get_agent_deployment(environment_id, agent_type)
            .await
    }

    async fn get_agent_secrets(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<HashMap<CanonicalAgentSecretPath, AgentSecret>, WorkerExecutorError> {
        self.inner.get_agent_secrets(environment_id).await
    }

    async fn get_agent_secret_revision(
        &self,
        environment_id: EnvironmentId,
        agent_secret_id: AgentSecretId,
        path: CanonicalAgentSecretPath,
        revision: AgentSecretRevision,
    ) -> Result<Option<AgentSecret>, WorkerExecutorError> {
        self.inner
            .get_agent_secret_revision(environment_id, agent_secret_id, path, revision)
            .await
    }

    async fn get_retry_policies(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Vec<NamedRetryPolicy>, WorkerExecutorError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.cancelled().await;
        }
        self.inner.get_retry_policies(environment_id).await
    }
}

const DRAIN_UPLOAD_FAILURE: &str = "injected request-body recording outage";

#[derive(Debug, Default)]
struct DrainUploadFailure {
    injected: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio_util::sync::CancellationToken,
}

#[derive(Debug)]
struct DrainFailureStorage {
    inner: Arc<dyn BlobStorage>,
    upload: Arc<DrainUploadFailure>,
}

#[async_trait::async_trait]
impl BlobStorageBackend for DrainFailureStorage {
    async fn get_raw_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner.get_raw(target, op, ns, path).await
    }

    async fn get_range_stream_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        offset: u64,
        length: u64,
    ) -> anyhow::Result<Option<BlobRangeStream>> {
        self.inner
            .get_range_stream(target, op, ns, path, offset, length)
            .await
    }

    async fn get_metadata_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<BlobMetadata>> {
        self.inner.get_metadata(target, op, ns, path).await
    }

    async fn put_raw_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        if matches!(&ns, BlobStorageNamespace::OplogPayload { .. })
            && matches!(
                deserialize::<HostRequest>(data),
                Ok(HostRequest::P3HttpClientRequestBodyFrame(HostRequestP3HttpClientRequestBodyFrame {
                    frame: SerializableP3HttpRequestBodyFrame::Data { bytes, .. }
                })) if bytes == b"hello"
            )
            && !self.upload.injected.swap(true, Ordering::SeqCst)
        {
            self.upload.entered.notify_one();
            self.upload.release.cancelled().await;
            anyhow::bail!(DRAIN_UPLOAD_FAILURE);
        }
        self.inner.put_raw(target, op, ns, path, data).await
    }

    async fn put_raw_if_absent_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<PutIfAbsent> {
        self.inner
            .put_raw_if_absent(target, op, ns, path, data)
            .await
    }

    async fn delete_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        self.inner.delete(target, op, ns, path).await
    }

    async fn create_dir_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        self.inner.create_dir(target, op, ns, path).await
    }

    async fn list_dir_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        self.inner.list_dir(target, op, ns, path).await
    }

    async fn list_blobs_below_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Box<[ListedBlob]>> {
        self.inner.list_blobs_below(target, op, ns, path).await
    }

    async fn delete_dir_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<u64>> {
        self.inner.delete_dir(target, op, ns, path).await
    }

    async fn exists_at(
        &self,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<ExistsResult> {
        self.inner.exists(target, op, ns, path).await
    }

    async fn copy_between_at(
        &self,
        target: &'static str,
        op: &'static str,
        from_ns: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_ns: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<bool> {
        match self
            .inner
            .copy_between(target, op, from_ns, from, to_ns, to)
            .await
        {
            Ok(()) => Ok(true),
            Err(error) if error.is::<BlobMissingError>() => Ok(false),
            Err(error) => Err(error),
        }
    }
}

async fn check_transport_retry_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    expect_retry: bool,
    fallback_retries: u32,
    policy: NamedRetryPolicy,
) -> anyhow::Result<()> {
    let (port, connections, mut errors, _server) = start_predicate_http_server(None).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(vec![
                policy,
                NamedRetryPolicy {
                    name: "transport-fallback".into(),
                    priority: 1,
                    predicate: Predicate::True,
                    policy: RetryPolicy::CountBox {
                        max_retries: fallback_retries,
                        inner: Box::new(RetryPolicy::Immediate),
                    },
                },
            ]),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_id!("HttpClient4");
    let worker = executor
        .start_agent_with(
            &component.id,
            name.clone(),
            HashMap::from([("PORT".into(), port.to_string())]),
            Vec::new(),
        )
        .await?;
    let result = executor
        .invoke_and_await_agent(&component, &name, "p3_terminal_post", data_value!())
        .await;
    if expect_retry {
        assert_eq!(result?.into_typed::<String>()?, "200 ok");
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert!(!oplog.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::Restart(_) | PublicOplogEntry::Suspend(_)
        )));
    } else {
        assert!(
            result.is_err(),
            "the selected policy must give up, not select the fallback"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }
    assert!(errors.try_recv().is_err(), "the HTTP peer failed");
    executor.check_oplog_is_queryable(&worker).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn status_filtered_union_does_not_fall_through_on_404(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (status, retries) in [(429, 5), (503, 3), (404, 0)] {
        let (port, requests, mut errors, _server) =
            start_predicate_http_server(Some(status)).await?;
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                retry_policies: Some(vec![
                    NamedRetryPolicy {
                        name: "http-status".into(),
                        priority: 20,
                        predicate: Predicate::True,
                        policy: RetryPolicy::Union(
                            Box::new(RetryPolicy::FilteredOn {
                                predicate: Predicate::PropEq {
                                    property: "status-code".into(),
                                    value: PredicateValue::Integer(429),
                                },
                                inner: Box::new(RetryPolicy::CountBox {
                                    max_retries: 5,
                                    inner: Box::new(RetryPolicy::Exponential {
                                        base_delay: Duration::from_millis(1),
                                        factor: 2.0,
                                    }),
                                }),
                            }),
                            Box::new(RetryPolicy::FilteredOn {
                                predicate: Predicate::PropIn {
                                    property: "status-code".into(),
                                    values: vec![502, 503, 504]
                                        .into_iter()
                                        .map(PredicateValue::Integer)
                                        .collect(),
                                },
                                inner: Box::new(RetryPolicy::CountBox {
                                    max_retries: 3,
                                    inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(
                                        5,
                                    ))),
                                }),
                            }),
                        ),
                    },
                    NamedRetryPolicy {
                        name: "fallback".into(),
                        priority: 10,
                        predicate: Predicate::PropExists("status-code".into()),
                        policy: RetryPolicy::CountBox {
                            max_retries: 1,
                            inner: Box::new(RetryPolicy::Immediate),
                        },
                    },
                ]),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = agent_id!("HttpClient4");
        let worker = executor
            .start_agent_with(
                &component.id,
                name.clone(),
                HashMap::from([("PORT".into(), port.to_string())]),
                Vec::new(),
            )
            .await?;
        let result = executor
            .invoke_and_await_agent(&component, &name, "p3_terminal_post", data_value!())
            .await?;
        assert_eq!(result.into_typed::<String>()?, format!("{status} stop"));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            retries + 1,
            "status: {status}"
        );
        assert!(errors.try_recv().is_err(), "the HTTP peer failed");
        executor.check_oplog_is_queryable(&worker).await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
async fn http_status_retry_policy_exposes_latest_response_when_exhausted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let (port, counter, idempotency_keys) = start_status_code_retry_http_server(20).await;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), port.to_string());
    let agent_id = agent_id!("HttpClient4");
    executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "post_with_status_retry_policy",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "500 retry-me");
    assert_eq!(counter.load(Ordering::SeqCst), 11);
    let idempotency_keys = idempotency_keys.lock().unwrap();
    let first_key = idempotency_keys[0]
        .as_ref()
        .expect("initial request must have an idempotency key");
    assert_eq!(idempotency_keys.len(), 11);
    assert!(
        idempotency_keys
            .iter()
            .all(|key| key.as_ref() == Some(first_key))
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn p3_status_retry_header_wait_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let (port, attempts, requests, mut replacement) =
        start_withheld_status_retry_http_server().await;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), port.to_string());
    let agent_id = agent_id!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id);
    let key = IdempotencyKey::fresh();
    let invocation = executor.invoke_and_await_agent_with_key(
        &component,
        &agent_id,
        &key,
        "post_with_status_retry_policy",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        _ = replacement.accepted() => {}
        result = &mut invocation => panic!("completed before replacement headers were withheld: {result:?}"),
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut invocation)
            .await
            .is_err(),
        "the invocation must stay pending while replacement headers are withheld"
    );
    assert!(executor.worker_is_loaded(&owned).await);
    let before_interrupt = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let send_start = before_interrupt
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) if params.function_name == "http::client::send" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("the HTTP send must have a durable Start before retry");
    let retry_error = before_interrupt
        .iter()
        .find(|entry| {
            matches!(&entry.entry,
                PublicOplogEntry::Error(params) if params.retry_from == send_start
            )
        })
        .expect("the retry decision must belong to the HTTP send")
        .clone();
    let retry_state = executor
        .attached_agent_status(&worker_id)
        .await?
        .current_retry_state;
    tokio::time::timeout(Duration::from_secs(2), executor.interrupt(&worker_id)).await??;
    let error = tokio::time::timeout(Duration::from_secs(2), &mut invocation)
        .await?
        .expect_err("interruption must not produce an HTTP result");
    assert!(error.to_string().contains("Interrupted via the Golem API"));
    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, Duration::from_secs(2))
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    tokio::time::timeout(Duration::from_secs(2), replacement.peer_closed()).await?;
    let retries = count_oplog_errors_containing(&executor, &worker_id, "in-function retry").await?;
    assert_eq!(retries, 1);

    executor.resume(&worker_id, false).await?;
    let resumed = executor.invoke_and_await_agent_with_key(
        &component,
        &agent_id,
        &key,
        "post_with_status_retry_policy",
        data_value!(),
    );
    tokio::pin!(resumed);
    tokio::select! {
        _ = replacement.resumed_accepted() => {}
        result = &mut resumed => panic!("completed before reconstructed request was gated: {result:?}"),
    }
    assert_eq!(
        executor
            .attached_agent_status(&worker_id)
            .await?
            .current_retry_state,
        retry_state
    );
    replacement.release_resumed();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), &mut resumed)
            .await??
            .into_typed::<String>()?,
        "200 status-retry-ok"
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker_id, "in-function retry").await?,
        retries
    );

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog.contains(&retry_error),
        "reconstruction must retain the original retry decision"
    );
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Jump(_))),
        "HTTP retry must not discard history"
    );
    assert_eq!(
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(params) if params.function_name == "http::client::send" =>
                    Some(entry.oplog_index),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![send_start],
        "reconstruction must repair the original send Start"
    );
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.idempotency_key == key)
    )).count(), 1);
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::AgentInvocationFinished(params)
            if params.method_name.as_ref().is_some_and(|name| name.replace('-', "_") == "post_with_status_retry_policy")
    )).count(), 1);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let first_key = requests[0]
        .idempotency_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .expect("HTTP idempotency key must be present");
    assert!(
        requests
            .iter()
            .all(|request| request.idempotency_key.as_deref() == Some(first_key))
    );
    for request in requests.iter() {
        assert_eq!(request.request_line, "POST / HTTP/1.1");
        assert_eq!(request.content_length, 9);
        assert_eq!(request.body, b"test-body");
    }
    Ok(())
}

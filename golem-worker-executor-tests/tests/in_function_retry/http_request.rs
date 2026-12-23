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

use super::InlineRetry;
use super::count_oplog_errors_containing;
use super::http_servers::{
    HeldAttemptServer, OpenUploadRetryServer, StatusRetryServer, WithheldRetryServer, read_request,
};
use crate::Tracing;
use golem_common::model::oplog::OplogErrorKind;
use golem_common::model::oplog::payload::types::SerializableP3HttpRequestBodyFrame;
use golem_common::model::oplog::payload::{HostRequest, HostRequestP3HttpClientRequestBodyFrame};
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{
    AgentStatus, IdempotencyKey, NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy,
};
use golem_common::serialization::decode;
use golem_common::{agent_key, data_value};
use golem_service_base::storage::blob::{BlobStorageNamespace, NormalizedBlobPath};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, assert_pending_for, spin_until, within};
use golem_test_framework::local_http::{RawHttpServer, read_request_headers};
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, WrappedBlobStorage, start_with_overrides,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long the interrupt test waits for the interrupt and for its effects.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const DRAIN_UPLOAD_FAILURE: &str = "injected request-body recording outage";

fn open_upload_retry_overrides() -> TestExecutorOverrides {
    let environment = Arc::new(TestEnvironmentStateService::default());
    environment.set_retry_policies(vec![NamedRetryPolicy {
        name: "open-upload-status".into(),
        priority: 100,
        predicate: Predicate::PropEq {
            property: "status-code".into(),
            value: PredicateValue::Integer(503),
        },
        policy: RetryPolicy::CountBox {
            max_retries: 2,
            inner: Box::new(RetryPolicy::Immediate),
        },
    }]);
    TestExecutorOverrides {
        environment_state_service: Some(environment),
        ..Default::default()
    }
}

#[test]
#[timeout("60s")]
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
    let server = OpenUploadRetryServer::start_with_truncated_response(
        vec![Some(503), Some(200), Some(200)],
        Some(2),
    )
    .await?;
    let context = TestContext::new(last_unique_id);
    let mut overrides = open_upload_retry_overrides();
    overrides.configure = Some(Arc::new(|config| {
        InlineRetry {
            max_attempts: 2,
            min_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            multiplier: 1.0,
            max_in_function_delay: Duration::from_secs(1),
        }
        .configure(config);
        config.oplog.max_operations_before_commit = 0;
    }));
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.server.env(), Vec::new())
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &name,
        "put_with_p3_response_failure",
        data_value!(late_upload_error),
    );
    tokio::pin!(invocation);
    let result = within(
        Duration::from_secs(10),
        "response resend while the guest writer awaits the response",
        &mut invocation,
    )
    .await;
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        2,
        "both the status retry and the response-read retry must be selected"
    );
    let result = result??.into_typed::<String>()?;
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
async fn p3_status_retry_completes_with_request_writer_open_until_response(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut server = OpenUploadRetryServer::start(vec![Some(503), Some(200)]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, open_upload_retry_overrides()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.server.env(), Vec::new())
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &name,
        "put_with_p3_body_continued_after_response_head",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        biased;
        event = server.accepted() => assert_eq!(event?, 1),
        result = &mut invocation => panic!("invocation completed before the early 503: {result:?}"),
    };
    let result = within(
        Duration::from_secs(10),
        "status retry while the guest writer awaits the response",
        &mut invocation,
    )
    .await;
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        1
    );
    let result = result??.into_typed::<String>()?;
    assert_eq!(result, "200 retry-ok transmit=Ok(())");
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
    Ok(())
}

#[test]
#[timeout("2m")]
async fn p3_status_retry_keeps_ephemeral_request_writer_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = OpenUploadRetryServer::start(vec![Some(503), Some(200)]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, open_upload_retry_overrides()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("EphemeralHttpClient4");
    let result = executor
        .invoke_and_await_agent(
            &component,
            &name,
            "put_with_p3_body_continued_after_response_head",
            data_value!(server.server.port()),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "200 retry-ok transmit=Ok(())");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
    assert!(!key.is_empty());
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
async fn p3_status_retry_exhausts_with_request_writer_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let server = OpenUploadRetryServer::start(vec![Some(503); 3]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, open_upload_retry_overrides()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.server.env(), Vec::new())
        .await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &name,
            "put_with_p3_body_open_until_response_read",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(result.starts_with("503 retry-ok transmit="), "{result}");
    assert_eq!(server.requests.lock().unwrap().len(), 3);
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        2
    );
    Ok(())
}

#[test]
#[timeout("90s")]
async fn p3_status_retry_preserves_open_writer_budget_after_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut server =
        OpenUploadRetryServer::start(vec![Some(503), None, Some(503), Some(503)]).await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, open_upload_retry_overrides()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.server.env(), Vec::new())
        .await?;
    let key = IdempotencyKey::fresh();
    let method = "put_with_p3_body_open_until_response_read";
    let stored_key = executor
        .external_invocation_key(&worker.agent_id, &key, method)
        .await?;
    executor
        .invoke_agent_with_key(&component, &name, &key, method, data_value!())
        .await?;
    assert_eq!(
        within(SETTLE_TIMEOUT, "first response", server.accepted()).await??,
        1
    );
    assert_eq!(
        within(SETTLE_TIMEOUT, "in-flight resend", server.accepted()).await??,
        2
    );
    let before_crash = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let retry = before_crash.iter().find(|entry| matches!(
        &entry.entry, PublicOplogEntry::Error(params) if params.error.contains("in-function retry")
    )).expect("the resend must follow a recorded retry").clone();

    executor.simulated_crash(&worker).await?;
    let result = executor
        .invoke_and_await_agent_with_key(&component, &name, &key, method, data_value!())
        .await?
        .into_typed::<String>()?;
    assert!(result.starts_with("503 retry-ok transmit="), "{result}");
    assert_eq!(server.requests.lock().unwrap().len(), 4);
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        2,
        "repair must neither reset nor charge the first retry again"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(oplog.contains(&retry));
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::Start(params) if params.function_name == "http::client::send"
    )).count(), 1);
    assert_eq!(oplog.iter().filter(|entry| matches!(
        &entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == stored_key)
    )).count(), 1);
    spin_until(SETTLE_TIMEOUT, "settled retry history", || async {
        let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        Ok(OplogShape::of(&oplog)
            .ensure_settled()
            .map_err(|error| error.to_string()))
    })
    .await?;

    executor.simulated_crash(&worker).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &name, "stored_full_response", data_value!())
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
#[timeout("2m")]
#[tracing::instrument]
async fn observational_status_give_up_keeps_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for status_policy in [false, true] {
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let (errors, mut received) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
        let server = RawHttpServer::serve(errors, {
            let connections = connections.clone();
            let requests = requests.clone();
            move |mut stream| {
                connections.fetch_add(1, Ordering::SeqCst);
                let requests = requests.clone();
                async move {
                    loop {
                        if stream.peek(&mut [0]).await? == 0 {
                            return Ok(());
                        }
                        read_request(&mut stream).await?;
                        requests.fetch_add(1, Ordering::SeqCst);
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await?;
                    }
                }
            }
        })
        .await?;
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
        let name = agent_key!("HttpClient4");
        let worker = executor
            .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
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
async fn status_retry_selects_agent_type_before_stepping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (body_filter, observational) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let requests = Arc::new(AtomicUsize::new(0));
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
        let server = RawHttpServer::serve(events, {
            let requests = requests.clone();
            move |mut stream| {
                let attempt = requests.fetch_add(1, Ordering::SeqCst);
                async move {
                    read_request(&mut stream).await?;
                    let status = if attempt == 0 { 503 } else { 200 };
                    stream.write_all(format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    ).as_bytes()).await?;
                    Ok(())
                }
            }
        })
        .await?;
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
                ..InlineRetry::FAST.overrides()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = agent_key!("HttpClient4");
        let worker = executor
            .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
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

        assert!(
            result.into_typed::<String>()?.starts_with("200 ok"),
            "agent-type must be present before selection: body_filter={body_filter}, observational={observational}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(received.try_recv().is_err(), "the HTTP peer failed");
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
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
        let requests = Arc::new(AtomicUsize::new(0));
        let (errors, mut received) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
        let server = RawHttpServer::serve(errors, {
            let requests = requests.clone();
            move |mut stream| {
                let requests = requests.clone();
                async move {
                    read_request(&mut stream).await?;
                    requests.fetch_add(1, Ordering::SeqCst);
                    stream.write_all(format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: 4\r\nConnection: close\r\n\r\nstop"
                    ).as_bytes()).await?;
                    Ok(())
                }
            }
        }).await?;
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
                ..InlineRetry::FAST.overrides()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = agent_key!("HttpClient4");
        let worker = executor
            .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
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
        assert!(received.try_recv().is_err(), "the HTTP peer failed");
        executor
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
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
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_at = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (errors, mut received) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
        let server = RawHttpServer::serve(errors, {
            let attempts = attempts.clone();
            let attempts_at = attempts_at.clone();
            move |mut stream| {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let attempts_at = attempts_at.clone();
                async move {
                    let mut request = read_request_headers(&mut stream).await?;
                    while !request.windows(5).any(|bytes| bytes == b"hello") {
                        let mut buffer = [0; 1024];
                        let read = stream.read(&mut buffer).await?;
                        anyhow::ensure!(read != 0, "upload closed before its first chunk");
                        request.extend_from_slice(&buffer[..read]);
                    }
                    attempts_at.lock().unwrap().push(std::time::Instant::now());
                    if attempt != 0 {
                        stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await?;
                    }
                    Ok(())
                }
            }
        })
        .await?;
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
                ..InlineRetry::FAST.overrides()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = if ephemeral {
            agent_key!("EphemeralHttpClient4")
        } else {
            agent_key!("HttpClient4")
        };
        let worker = if ephemeral {
            None
        } else {
            Some(
                executor
                    .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
                    .await?,
            )
        };

        let result = within(
            DRAIN_TIMEOUT,
            "the retry with an open request writer",
            executor.invoke_and_await_agent(
                &component,
                &name,
                "put_with_p3_body_open_until_response_read",
                if ephemeral {
                    data_value!(server.port())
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
            .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(
            entries.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
            1,
            "handoff to incomplete-send recovery must not charge another retry"
        );
        OplogShape::of(&entries).assert_settled();
        executor.check_oplog_is_queryable(&worker).await?;
    }
    Ok(())
}

#[derive(Debug, Default)]
struct DrainUploadFailure {
    injected: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl BlobStorageDecorator for DrainUploadFailure {
    async fn put_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target: &'static str,
        op: &'static str,
        ns: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        if matches!(&ns, BlobStorageNamespace::OplogPayload { .. })
            && matches!(
                decode::<HostRequest>(data),
                Ok(HostRequest::P3HttpClientRequestBodyFrame(HostRequestP3HttpClientRequestBodyFrame {
                    frame: SerializableP3HttpRequestBodyFrame::Data { bytes, .. }
                })) if bytes == b"hello"
            )
            && !self.injected.swap(true, Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.cancelled().await;
            anyhow::bail!(DRAIN_UPLOAD_FAILURE);
        }
        inner.put_raw(target, op, ns, path, data).await
    }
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
    check_body_drain_recording_failure(last_unique_id, deps, http_tests, false).await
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
    check_body_drain_recording_failure(last_unique_id, deps, http_tests, true).await
}

async fn check_body_drain_recording_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    status_failure: bool,
) -> anyhow::Result<()> {
    let upload = Arc::new(DrainUploadFailure::default());
    let _release_upload = upload.release.clone().drop_guard();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = RawHttpServer::serve(events.clone(), {
        let attempts = attempts.clone();
        move |mut stream| {
            let events = events.clone();
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt != 0 {
                    return Ok(());
                }
                let mut request = read_request_headers(&mut stream).await?;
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
                events.send(Ok(()))?;
                Ok(())
            }
        }
    })
    .await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.max_payload_size = 0;
                config.retry.min_delay = Duration::from_secs(60);
                config.retry.max_delay = Duration::from_secs(60);
            })),
            wrap_blob_storage: Some(upload.clone().wrap_blob_storage()),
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
                    inner: Box::new(RetryPolicy::Immediate),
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
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &name,
        "put_with_p3_body_open_until_response_read",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        event = received.recv() => event.expect("upload peer stopped")?,
        result = &mut invocation => panic!("upload completed before transport failure: {result:?}"),
    }
    let retry = within(DRAIN_TIMEOUT, "the inline retry decision", async {
        loop {
            if count_oplog_errors_containing(&executor, &worker, "in-function retry").await? == 1 {
                break Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    });
    tokio::select! {
        result = retry => result??,
        result = &mut invocation => panic!("upload drain completed before the recording failure: {result:?}"),
    }
    within(
        DRAIN_TIMEOUT,
        "the body-frame upload",
        upload.entered.notified(),
    )
    .await?;
    upload.release.cancel();
    let recovery = within(DRAIN_TIMEOUT, "the recording recovery error", async {
        loop {
            if count_oplog_errors_containing(&executor, &worker, DRAIN_UPLOAD_FAILURE).await? == 1 {
                break Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    });
    tokio::select! {
        result = recovery => result??,
        result = &mut invocation => panic!("recording failure reached the guest as a transport result: {result:?}"),
    }
    assert_pending_for(
        &mut invocation,
        Duration::from_millis(200),
        "recording recovery must not return a transport result to the guest",
    )
    .await;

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
        2
    );
    assert!(entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Error(error) if error.kind == OplogErrorKind::Recovery)));
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        1
    );
    assert!(!entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == send_start)));
    assert!(!entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(end) if end.start_index == send_start)));
    let invocation_id = entries
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(start) => match &start.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method) => Some(method.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .expect("the method must have started");
    OplogShape::of(&entries)
        .crashed_during(send_start)
        .in_flight(&invocation_id)
        .forbid("restart or suspension before interruption", |entry| {
            matches!(
                entry,
                PublicOplogEntry::Restart(_) | PublicOplogEntry::Suspend(_)
            )
        })
        .assert_settled();
    Ok(())
}

#[test]
#[timeout("2m")]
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
#[timeout("2m")]
async fn transport_retry_skips_status_policy_without_restarting(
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
            name: "http-busy".into(),
            priority: 20,
            predicate: Predicate::PropEq {
                property: "status-code".into(),
                value: PredicateValue::Integer(503),
            },
            policy: RetryPolicy::Never,
        },
    )
    .await
}

#[test]
#[timeout("2m")]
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
#[timeout("2m")]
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
#[timeout("2m")]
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
#[timeout("2m")]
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
#[timeout("2m")]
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
#[timeout("2m")]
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
async fn status_filtered_union_does_not_fall_through_on_404(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (status, retries) in [(429, 5), (503, 3), (404, 0)] {
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = requests.clone();
        let (errors, mut received) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
        let server = RawHttpServer::serve(errors, move |mut stream| {
            let observed = observed.clone();
            async move {
                read_request(&mut stream).await?;
                observed.fetch_add(1, Ordering::SeqCst);
                stream.write_all(format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: 4\r\nConnection: close\r\n\r\nstop"
                ).as_bytes()).await?;
                Ok(())
            }
        })
        .await?;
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
                ..InlineRetry::FAST.overrides()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, http_tests)
            .store()
            .await?;
        let name = agent_key!("HttpClient4");
        let worker = executor
            .start_agent_with(
                &component.id,
                name.clone(),
                HashMap::from([("PORT".into(), server.port().to_string())]),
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
        assert!(received.try_recv().is_err(), "the HTTP peer failed");
        executor.check_oplog_is_queryable(&worker).await?;
    }
    Ok(())
}

async fn check_transport_retry_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    expect_retry: bool,
    fallback_retries: u32,
    policy: NamedRetryPolicy,
) -> anyhow::Result<()> {
    let connections = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let (errors, mut received) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
    let server = RawHttpServer::serve(errors, {
        let connections = connections.clone();
        let requests = requests.clone();
        move |mut stream| {
            let attempt = connections.fetch_add(1, Ordering::SeqCst);
            let requests = requests.clone();
            async move {
                if attempt == 0 {
                    // No HTTP response exists, so this attempt has no status-code property.
                    drop(stream);
                    return Ok(());
                }
                read_request(&mut stream).await?;
                requests.fetch_add(1, Ordering::SeqCst);
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await?;
                Ok(())
            }
        }
    })
    .await?;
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
            ..InlineRetry::FAST.overrides()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &name, "p3_terminal_post", data_value!())
        .await;

    if !expect_retry {
        assert!(
            result.is_err(),
            "the selected policy must give up, not select the default"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert!(received.try_recv().is_err(), "the HTTP peer failed");
        assert_eq!(
            count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
            0
        );
        return Ok(());
    }

    assert_eq!(result?.into_typed::<String>()?, "200 ok");
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "only the successful attempt delivers a request"
    );
    assert!(received.try_recv().is_err(), "the HTTP peer failed");
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let retries: Vec<_> = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Error(error) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(
        retries.len(),
        1,
        "one transport failure must authorize one retry"
    );
    assert!(
        retries[0].retrying_start_index.is_some(),
        "the retry must stay inside the host call"
    );
    OplogShape::of(&oplog)
        .forbid("restart or suspension during inline retry", |entry| {
            matches!(
                entry,
                PublicOplogEntry::Restart(_) | PublicOplogEntry::Suspend(_)
            )
        })
        .assert_settled();
    Ok(())
}

#[test]
#[timeout("2m")]
async fn status_retry_still_selects_status_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let (errors, mut received) = tokio::sync::mpsc::unbounded_channel::<anyhow::Result<()>>();
    let server = RawHttpServer::serve(errors, {
        let requests = requests.clone();
        move |mut stream| {
            let requests = requests.clone();
            async move {
                read_request(&mut stream).await?;
                let response: &[u8] = if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                stream.write_all(response).await?;
                Ok(())
            }
        }
    })
    .await?;
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(vec![
                NamedRetryPolicy {
                    name: "http-busy".into(),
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
                    name: "default".into(),
                    priority: 0,
                    predicate: Predicate::True,
                    policy: RetryPolicy::Never,
                },
            ]),
            ..InlineRetry::FAST.overrides()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &name, "p3_terminal_post", data_value!())
        .await?;

    assert_eq!(result.into_typed::<String>()?, "200 ok");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "503 must select the status policy despite the Never default"
    );
    assert!(received.try_recv().is_err(), "the HTTP peer failed");
    executor
        .wait_for_status(&worker, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| {
            matches!(entry, PublicOplogEntry::Error(error) if error.retrying_start_index.is_some())
        }),
        1
    );
    OplogShape::of(&oplog)
        .forbid("restart or suspension during status retry", |entry| {
            matches!(
                entry,
                PublicOplogEntry::Restart(_) | PublicOplogEntry::Suspend(_)
            )
        })
        .assert_settled();
    Ok(())
}

#[test]
#[timeout("2m")]
async fn p3_transport_retry_body_drain_or_repair_backoff_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The interrupt may arrive during the drain or the recorded backoff after repair.
    stop_open_retry_body(last_unique_id, deps, http_tests, false, false).await
}

#[test]
#[timeout("2m")]
async fn p3_transport_retry_body_drain_observes_guest_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_retry_body(last_unique_id, deps, http_tests, true, false).await
}

#[test]
#[timeout("2m")]
async fn p3_status_retry_backoff_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_retry_body(last_unique_id, deps, http_tests, false, true).await
}

#[test]
#[timeout("2m")]
async fn p3_status_retry_backoff_observes_guest_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_retry_body(last_unique_id, deps, http_tests, true, true).await
}

async fn stop_open_retry_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    guest_cancel: bool,
    status_retry: bool,
) -> anyhow::Result<()> {
    const INTERRUPT_BACKOFF: Duration = Duration::from_secs(30);
    let attempts = Arc::new(AtomicUsize::new(0));
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = RawHttpServer::serve(events.clone(), {
        let attempts = attempts.clone();
        move |mut stream| {
            let events = events.clone();
            attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                let mut request = read_request_headers(&mut stream).await?;
                while !request.windows(5).any(|bytes| bytes == b"hello") {
                    let mut buffer = [0; 64];
                    let read = stream.read(&mut buffer).await?;
                    anyhow::ensure!(read != 0, "upload closed before its first chunk");
                    request.extend_from_slice(&buffer[..read]);
                }
                if status_retry {
                    stream
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await?;
                }
                // End the attempt before the still-open request producer's terminal.
                drop(stream);
                events.send(Ok(()))?;
                Ok(())
            }
        }
    })
    .await?;
    let context = TestContext::new(last_unique_id);
    let environment = Arc::new(TestEnvironmentStateService::default());
    if status_retry {
        environment.set_retry_policies(vec![
            NamedRetryPolicy {
                name: "open-upload-status".into(),
                priority: 100,
                predicate: Predicate::PropEq {
                    property: "status-code".into(),
                    value: PredicateValue::Integer(503),
                },
                policy: RetryPolicy::CountBox {
                    max_retries: 2,
                    inner: Box::new(RetryPolicy::Periodic(Duration::from_secs(10))),
                },
            },
            NamedRetryPolicy {
                name: "refuse-non-status-retry".into(),
                priority: 99,
                predicate: Predicate::True,
                policy: RetryPolicy::Never,
            },
        ]);
    } else if !guest_cancel {
        environment.set_retry_policies(vec![NamedRetryPolicy {
            name: "open-upload".into(),
            priority: 100,
            predicate: Predicate::True,
            policy: RetryPolicy::CountBox {
                max_retries: 1,
                inner: Box::new(RetryPolicy::Periodic(INTERRUPT_BACKOFF)),
            },
        }]);
    }
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                if !guest_cancel && !status_retry {
                    config.max_in_function_retry_delay = INTERRUPT_BACKOFF;
                }
            })),
            environment_state_service: Some(environment),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let name = agent_key!("HttpClient4");
    let worker = executor
        .start_agent_with(&component.id, name.clone(), server.env(), Vec::new())
        .await?;
    let method = if guest_cancel {
        "put_with_p3_small_body_open_until_response"
    } else {
        "put_with_p3_body_open_until_response_read"
    };
    let key = IdempotencyKey::fresh();
    let invocation =
        executor.invoke_and_await_agent_with_key(&component, &name, &key, method, data_value!());
    tokio::pin!(invocation);
    tokio::select! {
        event = received.recv() => event.expect("upload peer stopped")?,
        result = &mut invocation => panic!("upload completed before transport failure: {result:?}"),
    }
    let retry = spin_until(SETTLE_TIMEOUT, "the upload retry decision", || async {
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let send_start = entries.iter().find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == "http::client::send" => {
                Some(entry.oplog_index)
            }
            _ => None,
        });
        Ok(entries
            .into_iter()
            .find_map(|entry| match entry.entry {
                PublicOplogEntry::Error(error) if Some(error.retry_from) == send_start => {
                    Some(error.retry_from)
                }
                _ => None,
            })
            .ok_or_else(|| "no retry decision recorded".to_string()))
    });
    // Keep driving the guest while the transport drain or status backoff waits.
    let send_start = if guest_cancel {
        let result = within(
            SETTLE_TIMEOUT,
            "guest cancellation during upload drain",
            &mut invocation,
        )
        .await??;
        assert_eq!(result.into_typed::<String>()?, "timed-out-before-response");
        retry.await?
    } else {
        let send_start = tokio::select! {
            result = retry => result?,
            result = &mut invocation => panic!("upload drain completed before interruption: {result:?}"),
        };
        within(
            INTERRUPT_TIMEOUT,
            "interrupt during upload drain",
            executor.interrupt(&worker),
        )
        .await??;
        assert!(
            within(
                INTERRUPT_TIMEOUT,
                "interrupted upload drain",
                &mut invocation
            )
            .await?
            .is_err()
        );
        executor
            .wait_for_status(&worker, AgentStatus::Interrupted, INTERRUPT_TIMEOUT)
            .await?;
        send_start
    };
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "interruption or cancellation must stop the retry before its next attempt"
    );
    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(entries.iter().any(|entry| entry.oplog_index == send_start
        && matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "http::client::send")));
    assert_eq!(
        entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == send_start)),
        guest_cancel
    );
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
    let StatusRetryServer {
        port,
        attempts: counter,
        idempotency_keys,
    } = StatusRetryServer::start(20).await;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), port.to_string());
    let agent_id = agent_key!("HttpClient4");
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
async fn a_retry_policy_scope_applies_to_a_future_spawned_inside_it_and_ends_with_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let StatusRetryServer {
        port,
        attempts: counter,
        ..
    } = StatusRetryServer::start(20).await;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "post_in_and_after_status_retry_scope",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "500 retry-me|false|500 retry-me");
    assert_eq!(
        counter.load(Ordering::SeqCst),
        12,
        "the scoped policy retries the spawned POST ten times, and the POST after the scope once"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !oplog.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::SetRetryPolicy(_) | PublicOplogEntry::RemoveRetryPolicy(_)
        )),
        "a retry policy scope does not change the agent-wide policies"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stored_full_response", data_value!())
        .await?;
    assert_eq!(
        counter.load(Ordering::SeqCst),
        12,
        "replaying the completed POSTs sends nothing"
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn a_retry_policy_scope_reopened_by_replay_keeps_retrying_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let HeldAttemptServer {
        port,
        attempts: counter,
        held,
    } = HeldAttemptServer::start(4).await;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let key = IdempotencyKey::fresh();
    {
        let invocation = executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "post_in_and_after_status_retry_scope",
            data_value!(),
        );
        tokio::pin!(invocation);
        tokio::select! {
            _ = held.notified() => {}
            result = &mut invocation => panic!("completed before the scoped retry was held: {result:?}"),
        }
    }
    assert_eq!(counter.load(Ordering::SeqCst), 4);
    drop(executor);

    let executor = start_with_overrides(deps, &context, Default::default()).await?;
    let result = within(
        SETTLE_TIMEOUT,
        "the invocation with a retry scope",
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "post_in_and_after_status_retry_scope",
            data_value!(),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(result, "500 retry-me|false|500 retry-me");
    let attempts = counter.load(Ordering::SeqCst);
    assert_eq!(
        attempts, 13,
        "after the restart, the reopened scope retries the held POST until its ten retries are \
         used, and the POST after the scope is sent once; the held attempt is sent again"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !oplog.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::SetRetryPolicy(_) | PublicOplogEntry::RemoveRetryPolicy(_)
        )),
        "a retry policy scope does not change the agent-wide policies"
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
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
    let WithheldRetryServer {
        port,
        attempts,
        requests,
        response: mut replacement,
    } = WithheldRetryServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), port.to_string());
    let agent_id = agent_key!("HttpClient4");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    let owned = worker_id.clone();
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&worker_id.agent_id, &key, "post_with_status_retry_policy")
        .await?;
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
    assert_pending_for(
        &mut invocation,
        Duration::from_millis(200),
        "the invocation must stay pending while replacement headers are withheld",
    )
    .await;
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
        .attached_agent_status(&worker_id.agent_id)
        .await?
        .current_retry_state;
    within(
        INTERRUPT_TIMEOUT,
        "the interrupt",
        executor.interrupt(&worker_id),
    )
    .await??;
    let error = within(
        INTERRUPT_TIMEOUT,
        "the interrupted invocation",
        &mut invocation,
    )
    .await?
    .expect_err("interruption must not produce an HTTP result");
    assert!(error.to_string().contains("Interrupted via the Golem API"));
    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, INTERRUPT_TIMEOUT)
        .await?;
    assert!(!executor.worker_is_loaded(&owned).await);
    within(
        INTERRUPT_TIMEOUT,
        "the close of the replacement request",
        replacement.peer_closed(),
    )
    .await?;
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
            .attached_agent_status(&worker_id.agent_id)
            .await?
            .current_retry_state,
        retry_state
    );
    replacement.release_resumed();
    assert_eq!(
        within(
            Duration::from_secs(5),
            "the resumed invocation",
            &mut resumed
        )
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
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Revert(_))),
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
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(method) if method.invocation_id == stored_key)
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

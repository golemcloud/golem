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
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{AgentStatus, IdempotencyKey, OwnedAgentId};
use golem_common::model::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};
use golem_common::{agent_id, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::AsyncReadExt;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

use super::count_oplog_errors_containing;
use super::http_servers::{
    start_predicate_http_server, start_status_code_retry_http_server,
    start_withheld_status_retry_http_server,
};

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
async fn transport_retry_body_drain_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_transport_retry_body(last_unique_id, deps, http_tests, false).await
}

#[test]
#[timeout("2m")]
async fn transport_retry_body_drain_observes_guest_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    stop_open_transport_retry_body(last_unique_id, deps, http_tests, true).await
}

async fn stop_open_transport_retry_body(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    guest_cancel: bool,
) -> anyhow::Result<()> {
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
            drop(stream);
            let _ = failed.send(());
            while let Ok((stream, _)) = listener.accept().await {
                attempts.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
            Ok::<(), anyhow::Error>(())
        }
    }));
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            retry_policies: Some(vec![NamedRetryPolicy {
                name: "open-upload".into(),
                priority: 20,
                predicate: Predicate::True,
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
            result = retry => result??,
            result = &mut invocation => panic!("upload drain completed before interruption: {result:?}"),
        }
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
        1
    );
    assert_eq!(
        count_oplog_errors_containing(&executor, &worker, "in-function retry").await?,
        1
    );
    assert_eq!(
        entries.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == send_start)),
        guest_cancel
    );
    assert!(!entries.iter().any(|entry| matches!(
        &entry.entry,
        PublicOplogEntry::Restart(_) | PublicOplogEntry::Suspend(_)
    )));
    Ok(())
}

async fn check_transport_retry_policy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    expect_retry: bool,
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
                    priority: 0,
                    predicate: Predicate::True,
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
            "a false body filter must give up, not select the fallback"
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

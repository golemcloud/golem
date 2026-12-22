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

use super::count_oplog_errors_containing;
use super::http_servers::{
    HeldAttemptServer, OpenUploadRetryServer, StatusRetryServer, WithheldRetryServer,
};
use crate::Tracing;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{
    AgentStatus, IdempotencyKey, NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy,
};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, assert_pending_for, spin_until, within};
use golem_test_framework::local_http::{RawHttpServer, read_request_headers};
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
        "put_with_p3_body_open_until_response_read",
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
    assert!(result.starts_with("200 retry-ok transmit="), "{result}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
    assert!(!key.is_empty());
    for request in requests.iter() {
        assert_eq!(request.idempotency_key.as_ref(), Some(key));
        assert_eq!(request.request_line, "PUT /early-response HTTP/1.1");
        assert_eq!(request.body, b"hello");
    }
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
            "put_with_p3_body_open_until_response_read",
            data_value!(server.server.port()),
        )
        .await?
        .into_typed::<String>()?;
    assert!(result.starts_with("200 retry-ok transmit="), "{result}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
    assert!(!key.is_empty());
    assert!(requests.iter().all(|request| {
        request.idempotency_key.as_ref() == Some(key) && request.body == b"hello"
    }));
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
async fn p3_transport_retry_body_drain_observes_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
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
    }
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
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

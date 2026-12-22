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
use golem_common::{agent_id, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start_with_overrides,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

use super::count_oplog_errors_containing;
use super::http_servers::{
    start_open_upload_retry_http_server, start_status_code_retry_http_server,
    start_withheld_status_retry_http_server,
};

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
        "put_with_p3_status_retry_body_open_until_response_read",
        data_value!(0u64),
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
    assert!(result.starts_with("200 retry-ok transmit="), "{result}");
    {
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
        assert!(!key.is_empty());
        for request in requests.iter() {
            assert_eq!(request.idempotency_key.as_ref(), Some(key));
            assert_eq!(request.request_line, "PUT /early-response HTTP/1.1");
            assert_eq!(request.body, b"hello");
        }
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
            "put_with_p3_status_retry_body_open_until_response_read",
            data_value!(server.port),
        )
        .await?
        .into_typed::<String>()?;
    assert!(result.starts_with("200 retry-ok transmit="), "{result}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let key = requests[0].idempotency_key.as_ref().expect("HTTP key");
    assert!(requests.iter().all(|request| {
        request.idempotency_key.as_ref() == Some(key) && request.body == b"hello"
    }));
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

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
use super::http_servers::{HeldAttemptServer, StatusRetryServer, WithheldRetryServer};
use crate::Tracing;
use golem_common::model::InterruptKind;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{AgentStatus, IdempotencyKey};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, assert_pending_for, within};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, WorkerExecutorTestDependencies,
    start_with_overrides,
};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;
use test_r::{inherit_test_dep, test};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long the interrupt test waits for the interrupt and for its effects.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);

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
    assert_worker_error!(
        error,
        WorkerExecutorError::Interrupted {
            kind: InterruptKind::Interrupt(_)
        }
    );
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

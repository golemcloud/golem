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

use super::support::promise_id_from_value;
use super::*;
use anyhow::Context as _;
use golem_api_grpc::proto::golem::worker::{
    AgentTarget, InvocationFreshnessDisposition, InvocationStart, InvocationStatus, agent_target,
};
use golem_common::model::agent::{AgentMethodInput, JsonMethodInput};
use golem_common::model::caller::Caller;
use golem_common::model::oplog::{AgentError, OplogEntry, PublicAgentInvocation};
use golem_common::model::{AgentInvocation, InvocationRequestKey};
use golem_common::schema::IntoSchema;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::{CALL_TIMEOUT, GATE_TIMEOUT, poll_until, within};
use golem_test_framework::oplog::{Count, Key, OplogRules};
use golem_worker_executor::model::LookupResult;
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::assert_eq;
use test_r::{test, timeout};
use tokio::sync::oneshot;

/// How long a test waits for an interrupted agent to report its status.
const INTERRUPTED_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a test waits for queued invocations to show in the agent's metadata.
const PENDING_COUNT_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a test reads the agent's metadata again while it waits for queued invocations.
const PENDING_COUNT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How long a test waits for a suspended or cancelled invocation to reach the state it checks.
const CANCELLATION_TIMEOUT: Duration = Duration::from_secs(60);

/// How often a test reads the oplog again while it waits for an invocation to start.
const OPLOG_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn error_handling_when_worker_is_invoked_with_fewer_than_expected_parameters(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("FailingCounter", "fewer-than-expected-parameters-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let failure = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!())
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;
    assert!(failure.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
#[ignore] // TODO: Fix this test as part of the
async fn error_handling_when_worker_is_invoked_with_more_than_expected_parameters(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("Counter", "more-than-expected-parameters-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let failure = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "increment",
            data_value!("extra parameter"),
        )
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(failure.is_err());

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("6m")]
async fn invocation_queue_is_persistent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let response = Arc::new(Mutex::new("initial".to_string()));
    let response_clone = response.clone();
    let first_poll_release = Arc::new(Semaphore::new(0));
    let first_poll_release_clone = first_poll_release.clone();
    let (first_poll_entered_tx, first_poll_entered_rx) = oneshot::channel();
    let first_poll_entered_tx = Arc::new(Mutex::new(Some(first_poll_entered_tx)));

    let route = Router::new().route(
        "/poll",
        get(move || {
            let first_poll_release = first_poll_release_clone.clone();
            let first_poll_entered_tx = first_poll_entered_tx.clone();
            async move {
                let first_poll = first_poll_entered_tx.lock().unwrap().take();
                if let Some(entered) = first_poll {
                    let _ = entered.send(());
                    let permit = first_poll_release.acquire().await.unwrap();
                    permit.forget();
                }
                response_clone.lock().unwrap().clone()
            }
        }),
    );

    let http_server = LocalHttpServer::serve(route).await?;

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");

    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;

    executor.log_output(&worker_id).await?;

    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("done"))
        .await?;

    within(
        GATE_TIMEOUT,
        "the first poll of the poll loop",
        first_poll_entered_rx,
    )
    .await??;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    poll_until(
        PENDING_COUNT_TIMEOUT,
        PENDING_COUNT_POLL_INTERVAL,
        "three pending invocations",
        || async {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            Ok(if metadata.pending_invocation_count == 3 {
                Ok(())
            } else {
                Err(format!(
                    "{} pending invocations",
                    metadata.pending_invocation_count
                ))
            })
        },
    )
    .await?;

    executor.interrupt(&worker_id).await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, INTERRUPTED_TIMEOUT)
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    {
        let mut response = response.lock().unwrap();
        *response = "done".to_string();
    }
    first_poll_release.add_permits(1);

    let executor = executor.restart(Teardown::Drop).await?;

    executor
        .invoke_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;

    drop(http_server);

    assert_eq!(result.into_typed::<u64>()?, 4u64);

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invalid_fresh_invocations_leave_no_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter = agent_key!("Counter", "invalid-fresh-call");
    let worker_id = executor.keyed_agent_id(component.environment_id, &counter)?;
    for (method, params) in [
        ("WRONG", data_value!()),
        ("increment", data_value!("unexpected")),
    ] {
        assert!(
            executor
                .invoke_and_await_agent(&component, &counter, method, params)
                .await
                .is_err()
        );
        assert!(executor.get_worker_metadata(&worker_id).await.is_err());
        assert!(executor.stored_oplog(&worker_id.agent_id).await.is_empty());
        assert_eq!(executor.instance_load_count(&worker_id.agent_id), 0);
    }
    let json =
        AgentMethodInput::PublicJson(JsonMethodInput::capture(br#"{"unexpected":7}"#).unwrap());
    let start = {
        let mut start = executor
            .invocation(&component, "increment")
            .with_component_id()
            .build()?;
        start.target = Some(AgentTarget {
            target: Some(agent_target::Target::Key(
                counter.clone().try_into().map_err(anyhow::Error::msg)?,
            )),
        });
        start.idempotency_key = None;
        start.captured_method_input =
            Some(golem_common::serialization::serialize(&json).map_err(anyhow::Error::msg)?);
        start.request_key = Some(InvocationRequestKey::external(None, None).into());
        start
    };
    assert!(executor.invoke_agent_session(start).await.is_err());
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    assert!(executor.stored_oplog(&worker_id.agent_id).await.is_empty());
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 0);

    let (valid, invalid) = tokio::join!(
        executor.invoke_and_await_agent(&component, &counter, "increment", data_value!()),
        executor.invoke_and_await_agent(&component, &counter, "WRONG", data_value!()),
    );
    assert_eq!(valid?.into_typed::<u32>()?, 1);
    assert!(invalid.is_err());
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fenced_pre_guest_rejection_does_not_publish_a_recorded_rejection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.max_operations_before_commit = 100_000;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_key!("Counter", "fenced-pre-guest-rejection");
    executor
        .invoke_and_await_agent(&component, &name, "count", data_value!())
        .await?;
    let id = executor.keyed_agent_id(component.environment_id, &name)?;
    let mut rejection = executor
        .gate_before_next_oplog_commit(&id.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Error {
                    error: AgentError::InvalidRequest(_),
                    ..
                }
            )
        })
        .await;
    let invoke = {
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &name, "WRONG", data_value!())
                .await
        })
    };
    within(
        CALL_TIMEOUT,
        "the commit gate of the rejection",
        rejection.entered(),
    )
    .await?;
    take_agent_oplog_over_at_epoch(deps, &context, &id, 1).await?;
    rejection.release();
    let error = within(CALL_TIMEOUT, "the fenced invocation", invoke)
        .await??
        .expect_err("a refused rejection commit must not succeed");
    let details = format!("{error:#}");
    assert!(
        details.contains("fenced") || details.contains("Sharding not ready"),
        "{details}"
    );
    assert!(
        !executor
            .stored_oplog(&id.agent_id)
            .await
            .iter()
            .any(|entry| matches!(
                entry,
                OplogEntry::Error {
                    error: AgentError::InvalidRequest(_),
                    ..
                }
            )),
        "a fenced executor must not store the rejection"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn invoke_with_non_existing_function(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 1;
            config.invocation_results.hydrated_cache_capacity = 0;
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "invoke-with-non-existing-function");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &counter_id, "count", data_value!())
        .await?;
    let loads = executor.instance_load_count(&worker_id.agent_id);

    // Queue directly so the selected Store rejects this method.
    let rejected_key = InvocationId(uuid::Uuid::new_v4());
    let cancelled_key = InvocationId(uuid::Uuid::new_v4());
    let invocation = |key, method_name: &str| AgentInvocation::AgentMethod {
        ancestors: Default::default(),
        idempotency_key: key,
        method_name: method_name.to_string(),
        allow_streams: false,
        input: SchemaValue::Record { fields: vec![] }.try_into().unwrap(),
        invocation_context: InvocationContextStack::fresh(),
        caller: Caller::anonymous(),
        parent_invocation: None,
        scope_card: None,
        authority: None,
    };
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    let rejection = worker
        .clone()
        .invoke_and_await(invocation(rejected_key, "WRONG"))
        .await
        .unwrap_err();
    assert!(
        matches!(&rejection, WorkerExecutorError::InvalidRequest { details }
        if details.contains("WRONG") && details.contains("not found"))
    );
    let oplog = executor.stored_oplog(&worker_id.agent_id).await;
    assert!(oplog.windows(2).any(|pair| matches!(
        (&pair[0], &pair[1]),
        (
            OplogEntry::CancelPendingInvocation { invocation_id: cancelled, .. },
            OplogEntry::Error {
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(rejected),
                error: AgentError::InvalidRequest(details),
                ..
            }
        ) if *cancelled == rejected_key && *rejected == rejected_key && details.contains("WRONG")
    )));
    worker
        .schedule_invocation(
            invocation(cancelled_key, "increment"),
            jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1),
        )
        .await?;
    worker
        .cancel_invocation(cancelled_key, Some(&Caller::anonymous()))
        .await?;

    // The public ingress still returns a typed error for the same invalid method.
    let failure = executor
        .invoke_and_await_agent(&component, &counter_id, "WRONG", data_value!())
        .await;

    // Then we invoke an existing function, to prove the worker should not be in failed state
    let success = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    assert!(failure.is_err());
    assert_eq!(success.into_typed::<u32>()?, 1);
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), loads);

    for input in [
        SchemaValue::Record {
            fields: vec![SchemaValue::String("unexpected".into())],
        }
        .try_into()
        .unwrap(),
        AgentMethodInput::PublicJson(JsonMethodInput::capture(br#"{"unexpected":7}"#).unwrap()),
    ] {
        let mut rejected = invocation(InvocationId(uuid::Uuid::new_v4()), "increment");
        if let AgentInvocation::AgentMethod { input: value, .. } = &mut rejected {
            *value = input;
        }
        assert!(worker.clone().invoke_and_await(rejected).await.is_err());
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &counter_id, "count", data_value!())
            .await?
            .into_typed::<u32>()?,
        1
    );
    assert_eq!(executor.instance_load_count(&worker_id.agent_id), loads);

    drop(worker);
    executor.release().await?;
    let executor = start_with_overrides(deps, &context, overrides).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        2
    );
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    assert_eq!(
        worker.lookup_invocation_result(&rejected_key).await?,
        LookupResult::Complete(Err(rejection.clone()))
    );
    let rejected_entries = |entries: Vec<OplogEntry>| {
        entries
            .into_iter()
            .filter(|entry| match entry {
                OplogEntry::PendingAgentInvocation { invocation_id, .. }
                | OplogEntry::CancelPendingInvocation { invocation_id, .. } => {
                    *invocation_id == rejected_key
                }
                OplogEntry::Error { invocation_id, .. } => {
                    invocation_id.as_ref() == Some(&rejected_key)
                }
                _ => false,
            })
            .collect::<Vec<_>>()
    };
    let before_retry = rejected_entries(executor.stored_oplog(&worker_id.agent_id).await);
    assert_eq!(
        worker
            .clone()
            .invoke_and_await(invocation(rejected_key, "WRONG"))
            .await,
        Err(rejection)
    );
    assert_eq!(
        rejected_entries(executor.stored_oplog(&worker_id.agent_id).await),
        before_retry
    );
    assert_eq!(
        worker.lookup_invocation_result(&cancelled_key).await?,
        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
#[ignore] // TODO: FIX DURING THE FIRST CLASS AGENT SUPPORT EPIC
async fn invoke_with_wrong_parameters(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "invoke-with-wrong-parameters");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    // First we invoke an existing function with wrong parameters
    let failure = executor
        .invoke_and_await_agent(
            &component,
            &counter_id,
            "increment",
            data_value!("unexpected"),
        )
        .await;

    // Then we invoke an existing function to prove the worker should not be in failed state
    let success = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    assert!(failure.is_err());
    assert_eq!(success.into_typed::<u32>()?, 1);

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn stderr_returned_for_failed_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("FailingCounter", "failing-worker-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(5u64))
        .await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(50u64))
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result3 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    let (next, all) = executor
        .get_workers_metadata(
            &component.environment_id,
            &agent_id.agent_type,
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;

    assert!(result2.is_err());
    assert!(result3.is_err());

    let err2 = format!("{}", result2.err().unwrap());
    assert!(
        err2.contains("error log message"),
        "Expected 'error log message' in error: {err2}"
    );
    assert!(
        err2.contains("value is too large"),
        "Expected 'value is too large' in error: {err2}"
    );

    let err3 = format!("{}", result3.err().unwrap());
    assert!(
        err3.contains("error log message"),
        "Expected 'error log message' in error: {err3}"
    );
    assert!(
        err3.contains("value is too large"),
        "Expected 'value is too large' in error: {err3}"
    );

    assert_eq!(metadata.status, AgentStatus::Failed);
    assert!(metadata.last_error.is_some());
    assert_eq!(metadata.last_error_kind, Some(OplogErrorKind::Invocation));
    let last_error = metadata.last_error.unwrap();
    assert!(
        last_error.contains("error log message"),
        "Expected 'error log message' in last_error: {last_error}"
    );
    assert!(
        last_error.contains("value is too large"),
        "Expected 'value is too large' in last_error: {last_error}"
    );

    assert!(next.is_none());
    assert_eq!(all.len(), 1);
    assert!(all[0].last_error.is_some());
    assert_eq!(all[0].last_error_kind, Some(OplogErrorKind::Invocation));
    let all_last_error = all[0].last_error.clone().unwrap();
    assert!(
        all_last_error.contains("error log message"),
        "Expected 'error log message' in all[0].last_error: {all_last_error}"
    );
    assert!(
        all_last_error.contains("value is too large"),
        "Expected 'value is too large' in all[0].last_error: {all_last_error}"
    );

    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn cancelling_pending_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcBlockingCounter", "cancel-pending");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let ik1 = IdempotencyKey::fresh();
    let ik2 = IdempotencyKey::fresh();
    let ik3 = IdempotencyKey::fresh();
    let ik4 = IdempotencyKey::fresh();

    // inc_by(5) with ik1 - completes immediately
    executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &ik1, "inc_by", data_value!(5u64))
        .await?;

    // create_promise - returns a PromiseId
    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    // await_promise (fire-and-forget) - worker suspends
    let ik_await = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &ik_await,
            "await_promise",
            crate::raw_params(vec![promise_id_value.clone()]),
        )
        .await?;
    let stored_ik_await = executor
        .external_invocation_key(&worker_id.agent_id, &ik_await, "await_promise")
        .await?;
    poll_until(
        CANCELLATION_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "the await_promise invocation to start",
        || async {
            let started = executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .any(|entry| {
                    matches!(&entry.entry,
                        PublicOplogEntry::AgentInvocationStarted(parameters)
                            if matches!(&parameters.invocation,
                                PublicAgentInvocation::AgentMethodInvocation(method)
                                    if method.invocation_id == stored_ik_await))
                });
            Ok(if started {
                Ok(())
            } else {
                Err("not started".to_string())
            })
        },
    )
    .await?;

    // Queue inc_by(6) with ik2 and inc_by(7) with ik3 while suspended
    executor
        .invoke_agent_with_key(&component, &agent_id, &ik2, "inc_by", data_value!(6u64))
        .await?;

    executor
        .invoke_agent_with_key(&component, &agent_id, &ik3, "inc_by", data_value!(7u64))
        .await?;

    let stored_ik1 = executor
        .external_invocation_key(&worker_id.agent_id, &ik1, "inc_by")
        .await?;
    let stored_ik2 = executor
        .external_invocation_key(&worker_id.agent_id, &ik2, "inc_by")
        .await?;
    // A caller already waiting for ik2 is woken by its cancellation.
    let waiter = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let ik2 = ik2.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent_id,
                    &ik2,
                    "inc_by",
                    data_value!(6u64),
                )
                .await
        }
    });
    let cancel1 = executor.cancel_invocation(&worker_id, &stored_ik1).await;
    let cancel2 = executor.cancel_invocation(&worker_id, &stored_ik2).await;
    let waited = within(
        CANCELLATION_TIMEOUT,
        "the waiter of a cancelled invocation to be woken",
        waiter,
    )
    .await??;
    let waited_error =
        waited.expect_err("a waiter of a cancelled invocation must not get a result");
    assert_worker_error!(
        waited_error,
        WorkerExecutorError::InvocationCancelled,
        "expected a cancelled outcome"
    );
    // The running invocation accepts a cancel request, and a repeated request records nothing.
    for _ in 0..2 {
        assert!(
            executor
                .cancel_invocation(&worker_id, &stored_ik_await)
                .await?,
            "the cancel request of a running invocation is accepted"
        );
    }
    let requests = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::InvocationCancelRequested(parameters)
                    if parameters.invocation_id == stored_ik_await
            )
        })
        .count();
    assert_eq!(requests, 1, "one request entry for two requests");
    let stored_ik4 = executor
        .external_invocation_key(&worker_id.agent_id, &ik4, "inc_by")
        .await?;
    let cancel4 = executor.cancel_invocation(&worker_id, &stored_ik4).await;

    // Extract oplog_idx from promise value to complete it
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            vec![42],
        )
        .await?;

    // get_value should be 5 + 7 = 12 (ik1 already done, ik2 cancelled, ik3 goes through)
    let final_result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let final_value = final_result.into_typed::<u64>()?;

    assert!(cancel1.is_ok() && !cancel1.unwrap()); // cannot cancel a completed invocation
    assert!(cancel2.is_ok() && cancel2.unwrap());
    assert!(cancel4.is_err()); // cannot cancel a non-existing invocation
    assert_eq!(final_value, 12);

    // Reusing the cancelled key answers `cancelled` and does not run the call.
    let reused = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &ik2, "inc_by", data_value!(6u64))
        .await;
    let reused_error = reused.expect_err("a cancelled key must not run again");
    assert_worker_error!(
        reused_error,
        WorkerExecutorError::InvocationCancelled,
        "expected a cancelled outcome"
    );
    // A second cancel of the same key reports that it is no longer pending.
    assert!(!executor.cancel_invocation(&worker_id, &stored_ik2).await?);

    let lookup_status = |executor: &TestWorkerExecutor| {
        let start = InvocationStart {
            target: Some(id_target(&worker_id)),
            mode: AgentInvocationMode::Lookup as i32,
            idempotency_key: Some(IdempotencyKey::new(stored_ik2.to_string()).into()),
            component_owner_account_id: Some(component.account_id.into()),
            environment_id: Some(component.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            freshness_disposition: InvocationFreshnessDisposition::MayExist as i32,
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        };
        let executor = executor.clone();
        async move {
            executor
                .invoke_agent_session(start)
                .await
                .map(|result| result.status)
        }
    };
    assert_eq!(
        lookup_status(&executor).await?,
        Some(InvocationStatus::Cancelled as i32)
    );

    let executor = executor.restart(Teardown::Drop).await?;

    assert_eq!(
        lookup_status(&executor).await?,
        Some(InvocationStatus::Cancelled as i32)
    );

    let reused = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &ik2, "inc_by", data_value!(6u64))
        .await;
    let reused_error = reused.expect_err("a cancelled key must stay cancelled after a restart");
    assert_worker_error!(
        reused_error,
        WorkerExecutorError::InvocationCancelled,
        "expected a cancelled outcome after restart"
    );
    let value_after_restart = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value_after_restart, 12);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    OplogRules::of(&oplog)
        .invocation(Key::Method(stored_ik2))
        .started(Count::exactly(0))
        .and()
        .ensure()
        .context("a cancelled invocation must never start")?;
    Ok(())
}

/// What `GolemHostApi.resolve_component` in the `host_api_tests` component found.
#[derive(IntoSchema)]
struct ResolveComponentResult {
    component_found: bool,
    worker_found: bool,
    strict_worker_found: bool,
}

/// Test resolving a component_id from the name.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn resolve_components_from_name(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust_as_resolve_target")]
    agent_rpc_rust_as_resolve_target: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    // Make sure the name is unique
    let counter_component = executor
        .component_dep(
            &context.default_environment_id,
            agent_rpc_rust_as_resolve_target,
        )
        .store()
        .await?;

    let resolver_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let target_agent_id = agent_key!("RpcCounter", "counter-1");
    executor
        .start_agent(&counter_component.id, target_agent_id)
        .await?;

    let agent_id = agent_key!("GolemHostApi", "resolver-1");
    let resolve_worker = executor
        .start_agent(&resolver_component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &resolver_component,
            &agent_id,
            "resolve_component",
            data_value!(),
        )
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    assert_eq!(
        result,
        ResolveComponentResult {
            component_found: true,
            worker_found: true,
            strict_worker_found: false,
        }
        .to_value()
    );

    executor.check_oplog_is_queryable(&resolve_worker).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn error_handling_when_worker_is_invoked_with_wrong_parameter_type(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("FailingCounter", "wrong-parameter-type-1");
    let _worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let failure = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!("not-a-number"))
        .await;

    let success = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(5u64))
        .await;

    executor.check_oplog_is_queryable(&_worker_id).await?;
    drop(executor);

    assert!(failure.is_err());
    assert!(success.is_ok());
    Ok(())
}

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
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_cancel_request_waits_while_the_guest_is_inside_a_synchronous_import(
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
    let agent_id = agent_key!("RpcBlockingCounter", "cancel-in-sync-import");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    // Earlier invocations leave guest blocks behind that no input consumed.
    executor
        .invoke_and_await_agent(&component, &agent_id, "inc_by", data_value!(1u64))
        .await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "sleep_sync_then_await_cancel",
            data_value!(6000u64),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "sleep_sync_then_await_cancel")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_id).await?;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );

    tokio::time::sleep(Duration::from_secs(2)).await;
    let (requests, deliveries) = cancel_entries(&executor, &worker_id, &invocation_id).await?;
    assert_eq!(requests.len(), 1);
    assert!(
        deliveries.is_empty(),
        "a guest inside a synchronous import cannot receive the request"
    );

    let early = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "sleep_sync_then_await_cancel",
            data_value!(6000u64),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(!early);
    let (_, deliveries) = cancel_entries(&executor, &worker_id, &invocation_id).await?;
    assert_eq!(deliveries.len(), 1);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn the_cancel_future_resolves_when_the_request_reaches_the_invocation(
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
    let agent_id = agent_key!("RpcBlockingCounter", "cancel-future");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "await_cancel_request",
            data_value!(),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "await_cancel_request")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_id).await?;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );

    let result = tokio::time::timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "await_cancel_request",
            data_value!(),
        ),
    )
    .await
    .map_err(|_| anyhow!("the cancel future did not resolve"))??
    .into_typed::<String>()?;
    assert_eq!(result, "cancel request received");
    let (requests, deliveries) = cancel_entries(&executor, &worker_id, &invocation_id).await?;
    assert_eq!((requests.len(), deliveries.len()), (1, 1));

    // Replay resolves the future at the recorded delivery and records no second one.
    drop(executor);
    let executor = start(deps, &context).await?;
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value, 0);
    assert_eq!(
        cancel_entries(&executor, &worker_id, &invocation_id).await?,
        (requests, deliveries)
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn is_cancel_requested_answers_are_replayed_across_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const POLL_INTERVAL_MS: u64 = 100;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("RpcBlockingCounter", "cancel-poll");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "poll_cancel_request",
            data_value!(POLL_INTERVAL_MS),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "poll_cancel_request")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_id).await?;
    tokio::time::sleep(Duration::from_millis(5 * POLL_INTERVAL_MS)).await;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );
    let polls = tokio::time::timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "poll_cancel_request",
            data_value!(POLL_INTERVAL_MS),
        ),
    )
    .await
    .map_err(|_| anyhow!("the polling invocation did not see the request"))??
    .into_typed::<u32>()?;
    assert!(polls >= 1, "the first poll saw a request, got {polls}");
    let answers = is_cancel_requested_calls(&executor, &worker_id).await?;
    assert_eq!(answers, u64::from(polls) + 1);

    // Replay returns the recorded `false` answers, so the loop adds the same count again
    // instead of stopping at the first poll.
    drop(executor);
    let executor = start(deps, &context).await?;
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value, u64::from(polls));
    assert_eq!(
        is_cancel_requested_calls(&executor, &worker_id).await?,
        answers
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_cancel_request_raced_by_a_timer_replays_at_the_same_round(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const INTERVAL_MS: u64 = 20;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("RpcBlockingCounter", "cancel-tick");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "tick_until_cancel",
            data_value!(INTERVAL_MS),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "tick_until_cancel")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_id).await?;
    tokio::time::sleep(Duration::from_millis(10 * INTERVAL_MS)).await;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );
    let ticks = tokio::time::timeout(
        Duration::from_secs(60),
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "tick_until_cancel",
            data_value!(INTERVAL_MS),
        ),
    )
    .await
    .map_err(|_| anyhow!("the ticking invocation did not see the request"))??
    .into_typed::<u32>()?;
    let (requests, deliveries) = cancel_entries(&executor, &worker_id, &invocation_id).await?;
    assert_eq!((requests.len(), deliveries.len()), (1, 1));

    // Replay drops and recreates the cancel future in each round as live did, and delivers the
    // request in the same round.
    drop(executor);
    let executor = start(deps, &context).await?;
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value, u64::from(ticks));
    assert_eq!(
        cancel_entries(&executor, &worker_id, &invocation_id).await?,
        (requests, deliveries)
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// Counts the recorded `is-cancel-requested` calls of the agent.
async fn is_cancel_requested_calls(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<u64> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok(oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(parameters)
                    if parameters.function_name
                        == "golem::agent::invocation-context::is-cancel-requested"
            )
        })
        .count() as u64)
}

/// Waits until the oplog holds the `AgentInvocationStarted` of `invocation_id`.
async fn wait_until_started(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    invocation_id: &golem_common::model::InvocationId,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let started = executor
                .get_oplog(worker_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .any(|entry| {
                    matches!(&entry.entry,
                        PublicOplogEntry::AgentInvocationStarted(parameters)
                            if matches!(&parameters.invocation,
                                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(method)
                                    if method.invocation_id == *invocation_id))
                });
            if started {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?
}

/// The indices of the cancel request entries and cancel delivery markers of `invocation_id`.
async fn cancel_entries(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    invocation_id: &golem_common::model::InvocationId,
) -> anyhow::Result<(Vec<OplogIndex>, Vec<OplogIndex>)> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let mut requests = Vec::new();
    let mut deliveries = Vec::new();
    for entry in oplog {
        let index = entry.oplog_index;
        match &entry.entry {
            PublicOplogEntry::InvocationCancelRequested(parameters)
                if parameters.invocation_id == *invocation_id =>
            {
                requests.push(index)
            }
            PublicOplogEntry::InvocationCancelDelivered(parameters)
                if parameters.invocation_id == *invocation_id =>
            {
                deliveries.push(index)
            }
            _ => {}
        }
    }
    Ok((requests, deliveries))
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_cancel_request_reaches_a_blocked_invocation_once_across_restarts(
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
    let agent_id = agent_key!("RpcBlockingCounter", "cancel-delivery");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "await_promise_noting_cancel",
            crate::raw_params(vec![promise_id_value.clone()]),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "await_promise_noting_cancel")
        .await?;
    // The request is accepted once the invocation started; until then it would be withdrawn.
    wait_until_started(&executor, &worker_id, &invocation_id).await?;

    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?,
        "the cancel request of a running invocation is accepted"
    );
    // The guest waits for the promise without holding an import, so the request reaches it at
    // its block, also when the agent suspended meanwhile.
    let (requests, deliveries) = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let (requests, deliveries) =
                cancel_entries(&executor, &worker_id, &invocation_id).await?;
            if !deliveries.is_empty() {
                break anyhow::Ok((requests, deliveries));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the cancel request was not delivered to the blocked invocation"))??;
    assert_eq!(requests.len(), 1);
    assert_eq!(deliveries.len(), 1);
    assert!(requests[0] < deliveries[0]);

    // Replay delivers the request at its recorded marker, and records no second delivery.
    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            vec![42],
        )
        .await?;
    // The guest notes the request and goes on, so the invocation completes.
    let cancelled = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "await_promise_noting_cancel",
            crate::raw_params(vec![promise_id_value.clone()]),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(cancelled);
    assert_eq!(
        cancel_entries(&executor, &worker_id, &invocation_id).await?,
        (requests.clone(), deliveries.clone())
    );

    // A request after the invocation settled changes nothing.
    assert!(
        !executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );
    drop(executor);
    let executor = start(deps, &context).await?;
    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value, 0);
    assert_eq!(
        cancel_entries(&executor, &worker_id, &invocation_id).await?,
        (requests, deliveries)
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

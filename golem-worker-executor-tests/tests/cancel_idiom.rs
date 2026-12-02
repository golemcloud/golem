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

// The Rust SDK's cancel idiom: an agent method that reads `ctx.signal()` and returns the SDK's
// `Cancelled` error, or an error that converts from it, ends the invocation as `cancelled` when a
// cancel request was recorded for it, and as `failed` otherwise.

use crate::Tracing;
use anyhow::anyhow;
use golem_api_grpc::proto::golem::workerexecutor::v1::InvocationLifecycleState;
use golem_common::model::oplog::{AgentError, OplogEntry, OplogIndex, PublicOplogEntry};
use golem_common::model::{IdempotencyKey, InvocationId, OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, IntoSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);

const OUTCOME_TIMEOUT: Duration = Duration::from_secs(60);
/// The cause the host records when a method ends `cancelled` without a recorded request.
const UNREQUESTED_CANCEL: &str =
    "The agent returned `cancelled`, but no cancel request was recorded for the invocation";

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_method_that_honours_the_request_ends_cancelled_across_a_restart(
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
    let agent_id = agent_key!("RpcBlockingCounter", "idiom-cancelled");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let promise = create_promise(&executor, &component, &agent_id).await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "add_unless_cancelled",
            crate::raw_params(vec![promise.clone(), 5u64.to_value()]),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "add_unless_cancelled")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_id).await?;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );

    // The invocation ends cancelled, and the effect after the wait never happens.
    let outcome = wait_for_outcome(&executor, &worker_id, invocation_id).await?;
    assert_eq!(outcome, InvocationLifecycleState::Cancelled);
    assert_eq!(get_value(&executor, &component, &agent_id).await?, 5);
    assert_eq!(
        failures(&executor, &worker_id, &invocation_id).await,
        vec![AgentError::Cancelled]
    );

    // A late release of the promise and a real restart change nothing: replay reads the
    // cancelled terminal and does not decide it again.
    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .complete_promise(
            &context.default_environment_id,
            &promise_id(&promise),
            vec![1],
        )
        .await?;
    assert_eq!(get_value(&executor, &component, &agent_id).await?, 5);
    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_id).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        failures(&executor, &worker_id, &invocation_id).await,
        vec![AgentError::Cancelled]
    );
    OplogShape::of(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?).assert_settled();
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn returning_cancelled_without_a_request_fails_the_invocation(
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
    let agent_id = agent_key!("RpcBlockingCounter", "idiom-unrequested");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let key = IdempotencyKey::fresh();
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "add_and_claim_cancelled",
            data_value!(3u64),
        )
        .await;
    assert!(
        result.is_err(),
        "a cancelled end without a request is a failure"
    );
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "add_and_claim_cancelled")
        .await?;
    let check = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        assert_eq!(
            wait_for_outcome(executor, &worker_id, invocation_id).await?,
            InvocationLifecycleState::Failed
        );
        assert_eq!(
            failures(executor, &worker_id, &invocation_id).await,
            vec![AgentError::InternalError(UNREQUESTED_CANCEL.to_string())],
            "the failure names its cause"
        );
        // The method failed, the agent did not: its effect before the end stays.
        assert_eq!(get_value(executor, &component, &agent_id).await?, 3);
        Ok(())
    };
    check(&executor).await?;

    drop(executor);
    let executor = start(deps, &context).await?;
    check(&executor).await?;
    OplogShape::of(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?).assert_settled();
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_method_that_catches_the_request_completes(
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
    let agent_id = agent_key!("RpcBlockingCounter", "idiom-caught");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "add_after_cancel_request",
            data_value!(7u64),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "add_after_cancel_request")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_id).await?;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );

    let value = tokio::time::timeout(
        OUTCOME_TIMEOUT,
        executor.invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &key,
            "add_after_cancel_request",
            data_value!(7u64),
        ),
    )
    .await
    .map_err(|_| anyhow!("the invocation did not complete after the request"))??
    .into_typed::<u64>()?;
    assert_eq!(value, 7);
    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_id).await?,
        InvocationLifecycleState::Completed
    );
    assert!(
        failures(&executor, &worker_id, &invocation_id)
            .await
            .is_empty()
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn an_error_converted_from_cancelled_ends_cancelled_and_its_polls_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const INTERVAL_MS: u64 = 50;
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("RpcBlockingCounter", "idiom-converted");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key,
            "count_until_cancelled",
            data_value!(INTERVAL_MS),
        )
        .await?;
    let invocation_id = executor
        .external_invocation_key(&worker_id.agent_id, &key, "count_until_cancelled")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_id).await?;
    tokio::time::sleep(Duration::from_millis(5 * INTERVAL_MS)).await;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_id)
            .await?
    );

    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_id).await?,
        InvocationLifecycleState::Cancelled
    );
    let counted = get_value(&executor, &component, &agent_id).await?;
    assert!(counted >= 1, "the loop counted before the request");
    let polls = is_cancel_requested_calls(&executor, &worker_id).await?;
    // Each round asks once, and the loop leaves at the first `true`.
    assert_eq!(polls, counted + 1);

    // Replay returns the recorded answers, so the loop counts the same rounds again and asks
    // the host nothing new.
    drop(executor);
    let executor = start(deps, &context).await?;
    assert_eq!(get_value(&executor, &component, &agent_id).await?, counted);
    assert_eq!(
        is_cancel_requested_calls(&executor, &worker_id).await?,
        polls
    );
    assert_eq!(
        failures(&executor, &worker_id, &invocation_id).await,
        vec![AgentError::Cancelled]
    );
    OplogShape::of(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?).assert_settled();
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_request_cancels_one_invocation_of_a_non_serial_agent_and_not_the_other(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent_id = agent_key!("SharedTally", "idiom-overlap");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let mut releases = Vec::new();
    for _ in 0..2 {
        releases.push(
            executor
                .invoke_and_await_agent(&component, &agent_id, "create_release", data_value!())
                .await?
                .into_return_value()
                .ok_or_else(|| anyhow!("expected a promise"))?,
        );
    }
    let (release_a, release_b) = (&releases[0], &releases[1]);

    // A starts first and B second. B gets the request and ends while A still waits; A ends
    // after it, at its release.
    let key_a = IdempotencyKey::fresh();
    let key_b = IdempotencyKey::fresh();
    for (key, release, amount) in [(&key_a, release_a, 10u64), (&key_b, release_b, 20u64)] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                key,
                "add_unless_cancelled",
                crate::raw_params(vec![release.clone(), amount.to_value()]),
            )
            .await?;
    }
    let invocation_a = executor
        .external_invocation_key(&worker_id.agent_id, &key_a, "add_unless_cancelled")
        .await?;
    let invocation_b = executor
        .external_invocation_key(&worker_id.agent_id, &key_b, "add_unless_cancelled")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_a).await?;
    wait_until_started(&executor, &worker_id, &invocation_b).await?;

    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_b)
            .await?
    );
    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_b).await?,
        InvocationLifecycleState::Cancelled
    );
    let summary_a = executor
        .get_invocation(&worker_id.agent_id, worker_id.environment_id, invocation_a)
        .await?
        .map_err(|error| anyhow!("{error:?}"))?
        .ok_or_else(|| anyhow!("A is not listed"))?;
    assert!(
        !summary_a.cancel_requested,
        "the request of B is not a request of A"
    );

    executor
        .complete_promise(
            &context.default_environment_id,
            &promise_id(release_a),
            vec![1],
        )
        .await?;
    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_a).await?,
        InvocationLifecycleState::Completed
    );

    // A restart replays both ends: B stays cancelled without adding, and A's addition stays.
    let check = async |executor: &TestWorkerExecutor| -> anyhow::Result<()> {
        let additions = executor
            .invoke_and_await_agent(&component, &agent_id, "additions", data_value!())
            .await?
            .into_typed::<Vec<u64>>()?;
        assert_eq!(additions, vec![10], "only A added");
        assert_eq!(
            failures(executor, &worker_id, &invocation_b).await,
            vec![AgentError::Cancelled]
        );
        assert!(
            failures(executor, &worker_id, &invocation_a)
                .await
                .is_empty()
        );
        Ok(())
    };
    check(&executor).await?;
    drop(executor);
    let executor = start(deps, &context).await?;
    check(&executor).await?;
    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_b).await?,
        InvocationLifecycleState::Cancelled
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn dropping_an_awaited_call_cancels_a_callee_that_honours_the_request(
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
    let callee_id = agent_key!("RpcBlockingCounter", "idiom-dropped-callee");
    let callee = executor
        .start_agent(&component.id, callee_id.clone())
        .await?;
    let caller_id = agent_key!("CancelTester", "idiom-dropped-caller");
    executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let promise = create_promise(&executor, &component, &callee_id).await?;
    let drop_after = create_promise(&executor, &component, &caller_id).await?;

    executor
        .invoke_agent(
            &component,
            &caller_id,
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                "idiom-dropped-callee".to_string().to_value(),
                promise.clone(),
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    // Once the callee runs the call, the caller drops it.
    let callee_invocation = tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            if let Some(id) = started_invocation(&executor, &callee, "add_unless_cancelled").await?
            {
                break anyhow::Ok(id);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the callee did not start the call"))??;
    executor
        .complete_promise(
            &context.default_environment_id,
            &promise_id(&drop_after),
            vec![1],
        )
        .await?;

    assert_eq!(
        wait_for_outcome(&executor, &callee, callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        get_value(&executor, &component, &callee_id).await?,
        4,
        "the callee stopped before its second effect"
    );
    executor.check_oplog_is_queryable(&callee).await?;
    Ok(())
}

async fn create_promise(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<SchemaValue> {
    executor
        .invoke_and_await_agent(component, agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected a promise"))
}

fn promise_id(value: &SchemaValue) -> PromiseId {
    PromiseId::from_value(value).expect("expected a promise ID returned by the guest")
}

async fn get_value(
    executor: &TestWorkerExecutor,
    component: &golem_common::model::component::ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<u64> {
    executor
        .invoke_and_await_agent(component, agent_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()
}

/// Waits until the oplog holds the `AgentInvocationStarted` of `invocation_id`.
async fn wait_until_started(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    invocation_id: &InvocationId,
) -> anyhow::Result<()> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            let started = executor
                .stored_oplog(&worker_id.agent_id)
                .await
                .iter()
                .any(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id: started, .. } if started == invocation_id));
            if started {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the invocation did not start"))?
}

/// The ID of the started invocation of `method` on the agent, if any.
async fn started_invocation(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<Option<InvocationId>> {
    Ok(executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .find_map(|entry| match entry.entry {
            PublicOplogEntry::AgentInvocationStarted(parameters) => match parameters.invocation {
                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(
                    invocation,
                ) if invocation.method_name == method => Some(invocation.invocation_id),
                _ => None,
            },
            _ => None,
        }))
}

/// Waits until the invocation's state is terminal, and returns it.
async fn wait_for_outcome(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    invocation_id: InvocationId,
) -> anyhow::Result<InvocationLifecycleState> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            let summary = executor
                .get_invocation(&worker_id.agent_id, worker_id.environment_id, invocation_id)
                .await?
                .map_err(|error| anyhow!("{error:?}"))?;
            if let Some(summary) = summary {
                let state = InvocationLifecycleState::try_from(summary.state)?;
                if matches!(
                    state,
                    InvocationLifecycleState::Completed
                        | InvocationLifecycleState::Failed
                        | InvocationLifecycleState::Cancelled
                        | InvocationLifecycleState::BackgroundFailed
                ) {
                    break anyhow::Ok(state);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the invocation did not end"))?
}

/// The errors of the recorded `AgentInvocationFailed` entries of `invocation_id`.
async fn failures(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    invocation_id: &InvocationId,
) -> Vec<AgentError> {
    executor
        .stored_oplog(&worker_id.agent_id)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            OplogEntry::AgentInvocationFailed {
                invocation_id: failed,
                error,
                ..
            } if failed == *invocation_id => Some(error),
            _ => None,
        })
        .collect()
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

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
use golem_common::model::agent::{ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget};
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::{StreamItemsPayload, StreamRecordReference};
use golem_common::model::oplog::{
    AgentError, AwaitedRpcRecord, OplogEntry, OplogIndex, OplogPayload, PublicAgentInvocation,
    PublicOplogEntry,
};
use golem_common::model::{AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, IntoSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{TestDsl, spin_until};
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor_test_utils::agent_deployments_service::DisabledEnvironmentStateService;
use golem_worker_executor_test_utils::{
    HeldCancels, LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, is_abandoned_checkpoint,
    remove_cached_status_and_result_index, start, start_with_overrides,
    take_agent_oplog_over_at_epoch,
};
use pretty_assertions::assert_eq;
use prost::Message;
use std::sync::Arc;
use std::time::Duration;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};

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
inherit_test_dep!(
    #[tagged_as("agent_rpc")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("custom_durability_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit_gc")]
    PrecompiledComponent
);

define_matrix_dimension!(moonbit_backend: PrecompiledComponent -> "agent_sdk_moonbit", "agent_sdk_moonbit_gc");

const OUTCOME_TIMEOUT: Duration = Duration::from_secs(60);
/// The cause the host records when a method ends `cancelled` without a recorded request.
const UNREQUESTED_CANCEL: &str =
    "The agent returned `cancelled`, but no cancel request was recorded for the invocation";

#[test]
#[timeout("4m")]
async fn effect_cancellation_is_isolated_between_default_concurrent_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("custom_durability_effect")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let key = agent_key!("EffectCustomDurability", "overlapping-cancellation");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    let mut invocations = Vec::new();
    for _ in 0..2 {
        let request = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &key,
                &request,
                "waitForCancellation",
                data_value!(false),
            )
            .await?;
        let invocation = executor
            .external_invocation_key(&worker.agent_id, &request, "waitForCancellation")
            .await?;
        wait_until_started(&executor, &worker, &invocation).await?;
        invocations.push(invocation);
    }
    let [a, b] = invocations.as_slice() else {
        unreachable!()
    };
    assert!(executor.cancel_invocation(&worker, a).await?);
    assert_eq!(
        wait_for_outcome(&executor, &worker, *a).await?,
        InvocationLifecycleState::Cancelled
    );
    wait_for_terminal_work(&executor, &worker, a).await?;
    let sibling = executor
        .get_invocation(&worker.agent_id, worker.environment_id, *b)
        .await?
        .map_err(|error| anyhow!("{error:?}"))?
        .expect("running sibling");
    assert_eq!(
        InvocationLifecycleState::try_from(sibling.state)?,
        InvocationLifecycleState::Running
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<f64>(&component, &key, "finalizerCount", data_value!())
            .await?,
        1.0
    );
    assert!(executor.cancel_invocation(&worker, b).await?);
    assert_eq!(
        wait_for_outcome(&executor, &worker, *b).await?,
        InvocationLifecycleState::Cancelled
    );
    wait_for_terminal_work(&executor, &worker, b).await?;
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<f64>(&component, &key, "finalizerCount", data_value!())
            .await?,
        2.0
    );
    OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn effect_cancellation_joins_finalizers_and_preserves_their_failures(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("custom_durability_effect")] effect_component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, effect_component)
        .store()
        .await?;
    let mut invocations = Vec::new();
    for (fail_finalizer, expected) in [
        (false, InvocationLifecycleState::Cancelled),
        (true, InvocationLifecycleState::Failed),
    ] {
        let agent_id = agent_key!("EffectCustomDurability", format!("cancel-{fail_finalizer}"));
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "waitForCancellation",
                data_value!(fail_finalizer),
            )
            .await?;
        let invocation_id = executor
            .external_invocation_key(&worker_id.agent_id, &key, "waitForCancellation")
            .await?;
        wait_until_started(&executor, &worker_id, &invocation_id).await?;
        assert!(
            executor
                .cancel_invocation(&worker_id, &invocation_id)
                .await?
        );
        assert_eq!(
            wait_for_outcome(&executor, &worker_id, invocation_id).await?,
            expected
        );
        if fail_finalizer {
            assert!(
                executor
                    .get_worker_metadata(&worker_id)
                    .await?
                    .last_error
                    .is_some_and(|error| error.contains("unrelated finalizer failure"))
            );
        } else {
            executor
                .wait_for_status(
                    &worker_id,
                    golem_common::model::AgentStatus::Idle,
                    OUTCOME_TIMEOUT,
                )
                .await?;
            assert_eq!(
                executor
                    .invoke_and_await_agent(&component, &agent_id, "finalizerCount", data_value!())
                    .await?
                    .into_typed::<f64>()?,
                1.0
            );
        }
        invocations.push((worker_id, invocation_id, expected, agent_id));
    }
    drop(executor);
    let executor = start(deps, &context).await?;
    for (worker_id, invocation_id, expected, agent_id) in invocations {
        assert_eq!(
            wait_for_outcome(&executor, &worker_id, invocation_id).await?,
            expected
        );
        if expected == InvocationLifecycleState::Cancelled {
            assert_eq!(
                executor
                    .invoke_and_await_agent(&component, &agent_id, "finalizerCount", data_value!())
                    .await?
                    .into_typed::<f64>()?,
                1.0
            );
        } else {
            assert!(
                executor
                    .get_worker_metadata(&worker_id)
                    .await?
                    .last_error
                    .is_some_and(|error| error.contains("unrelated finalizer failure"))
            );
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn scala_signal_classifies_cancellation_without_pinning_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_scala")] scala_component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, scala_component)
        .store()
        .await?;
    let mut invocations = Vec::new();
    for (outcome, expected) in [
        ("cancelled", InvocationLifecycleState::Cancelled),
        ("completed", InvocationLifecycleState::Completed),
        ("failed", InvocationLifecycleState::Failed),
    ] {
        let agent_id = agent_key!("ScalaCustomDurability", outcome);
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "waitForCancellation",
                data_value!(outcome),
            )
            .await?;
        let invocation_id = executor
            .external_invocation_key(&worker_id.agent_id, &key, "waitForCancellation")
            .await?;
        wait_until_started(&executor, &worker_id, &invocation_id).await?;
        assert!(
            executor
                .cancel_invocation(&worker_id, &invocation_id)
                .await?
        );
        assert_eq!(
            wait_for_outcome(&executor, &worker_id, invocation_id).await?,
            expected
        );
        executor
            .wait_for_status(
                &worker_id,
                golem_common::model::AgentStatus::Idle,
                OUTCOME_TIMEOUT,
            )
            .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent_id, "completedCount", data_value!())
                .await?
                .into_typed::<i32>()?,
            if outcome == "completed" { 1 } else { 0 }
        );
        invocations.push((worker_id, invocation_id, expected));
    }
    drop(executor);
    let executor = start(deps, &context).await?;
    for (worker_id, invocation_id, expected) in invocations {
        assert_eq!(
            wait_for_outcome(&executor, &worker_id, invocation_id).await?,
            expected
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ts_signal_classifies_cancellation_without_pinning_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let mut invocations = Vec::new();
    for (outcome, expected) in [
        ("cancelled", InvocationLifecycleState::Cancelled),
        ("completed", InvocationLifecycleState::Completed),
        ("failed", InvocationLifecycleState::Failed),
    ] {
        let agent_id = agent_key!("TsBlockingAgent", outcome);
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "waitForCancellation",
                data_value!(outcome),
            )
            .await?;
        let invocation_id = executor
            .external_invocation_key(&worker_id.agent_id, &key, "waitForCancellation")
            .await?;
        wait_until_started(&executor, &worker_id, &invocation_id).await?;
        assert!(
            executor
                .cancel_invocation(&worker_id, &invocation_id)
                .await?
        );
        assert_eq!(
            wait_for_outcome(&executor, &worker_id, invocation_id).await?,
            expected
        );
        executor
            .wait_for_status(
                &worker_id,
                golem_common::model::AgentStatus::Idle,
                OUTCOME_TIMEOUT,
            )
            .await?;
        let count = executor
            .invoke_and_await_agent(&component, &agent_id, "getCompletedCount", data_value!())
            .await?
            .into_typed::<f64>()?;
        assert_eq!(count, if outcome == "completed" { 1.0 } else { 0.0 });
        invocations.push((worker_id, invocation_id, expected));
    }
    drop(executor);
    let executor = start(deps, &context).await?;
    for (worker_id, invocation_id, expected) in invocations {
        assert_eq!(
            wait_for_outcome(&executor, &worker_id, invocation_id).await?,
            expected
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn go_context_classifies_cancellation_and_replays_the_outcome(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    sdk_context_classifies_cancellation_and_replays_the_outcome(
        last_unique_id,
        deps,
        fixture,
        "GoCancellation",
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn moonbit_context_classifies_cancellation_and_replays_the_outcome(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(moonbit_backend)] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    sdk_context_classifies_cancellation_and_replays_the_outcome(
        last_unique_id,
        deps,
        fixture,
        "MoonbitCancellation",
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn moonbit_constructor_translates_only_the_cancellation_marker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(moonbit_backend)] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    for (name, expected) in [
        ("constructor-cancelled", UNREQUESTED_CANCEL),
        ("constructor-failed", "constructor failure"),
    ] {
        let agent_id = agent_key!("MoonbitCancellation", name);
        let worker = crate::agent::keyed_agent_id(component.environment_id, &agent_id);
        for cold in [false, true] {
            if cold {
                executor.release().await?;
                executor = start(deps, &context).await?;
            }
            let failure = executor
                .try_start_agent(&component.id, agent_id.clone())
                .await?
                .expect_err("the constructor must fail");
            match failure {
                WorkerExecutorError::AgentCreationFailed { agent_id, details } => {
                    assert_eq!(agent_id, worker.agent_id);
                    assert!(details.contains(expected), "{details}");
                }
                other => anyhow::bail!("unexpected constructor failure: {other:?}"),
            }
        }
        let history = executor.stored_oplog(&worker.agent_id).await;
        assert_eq!(
            history
                .iter()
                .filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
                .count(),
            1
        );
        assert!(
            !history
                .iter()
                .any(|entry| matches!(entry, OplogEntry::InvocationCancelRequested { .. }))
        );
    }
    Ok(())
}

async fn sdk_context_classifies_cancellation_and_replays_the_outcome(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    agent_type: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let mut invocations = Vec::new();
    for (outcome, expected) in [
        ("cancelled", InvocationLifecycleState::Cancelled),
        ("completed", InvocationLifecycleState::Completed),
        ("failed", InvocationLifecycleState::Failed),
        ("unrequested", InvocationLifecycleState::Failed),
    ] {
        let agent_id = agent_key!(agent_type, outcome);
        let worker = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        let method = if outcome == "unrequested" {
            "unrequested"
        } else {
            "wait"
        };
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                method,
                if outcome == "unrequested" {
                    data_value!()
                } else {
                    data_value!(outcome)
                },
            )
            .await?;
        let id = executor
            .external_invocation_key(&worker.agent_id, &key, method)
            .await?;
        if outcome != "unrequested" {
            wait_until_started(&executor, &worker, &id).await?;
            assert!(executor.cancel_invocation(&worker, &id).await?);
        }
        assert_eq!(wait_for_outcome(&executor, &worker, id).await?, expected);
        assert_eq!(
            cancel_requests(&executor, &worker, &id).await,
            usize::from(outcome != "unrequested")
        );
        if outcome == "unrequested" {
            assert_eq!(
                failures(&executor, &worker, &id).await,
                vec![AgentError::InternalError(UNREQUESTED_CANCEL.to_string())]
            );
        }
        wait_for_terminal_work(&executor, &worker, &id).await?;
        OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
        invocations.push((worker, agent_id, id, expected));
    }
    drop(executor);
    let executor = start(deps, &context).await?;
    for (worker, agent_id, id, expected) in invocations {
        assert_eq!(wait_for_outcome(&executor, &worker, id).await?, expected);
        if expected != InvocationLifecycleState::Failed {
            assert_eq!(
                executor
                    .invoke_and_await_agent(&component, &agent_id, "normal", data_value!())
                    .await?
                    .into_typed::<String>()?,
                "normal"
            );
            wait_for_terminal_work(&executor, &worker, &id).await?;
            assert_eq!(cancel_requests(&executor, &worker, &id).await, 1);
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn moonbit_polling_is_sticky_and_a_dropped_waiter_does_not_pin_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(moonbit_backend)] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent_id = agent_key!("MoonbitCancellation", "polling");
    let worker = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let gate_index = executor
        .invoke_and_await_agent(&component, &agent_id, "create_gate", data_value!())
        .await?
        .into_typed::<u64>()?;
    let gate = executor
        .promise_id(&worker, OplogIndex::from_u64(gate_index))
        .await?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent_id, &key, "poll", data_value!())
        .await?;
    let id = executor
        .external_invocation_key(&worker.agent_id, &key, "poll")
        .await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while is_cancel_requested_calls(&executor, &worker).await? != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    assert!(executor.cancel_invocation(&worker, &id).await?);
    executor
        .complete_promise(&worker.environment_id, &gate, vec![1])
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(&component, &agent_id, &key, "poll", data_value!())
            .await?
            .into_typed::<String>()?,
        "polled"
    );
    wait_for_terminal_work(&executor, &worker, &id).await?;
    assert_eq!(is_cancel_requested_calls(&executor, &worker).await?, 2);
    assert_eq!(cancel_requests(&executor, &worker, &id).await, 1);
    drop(executor);
    let executor = start(deps, &context).await?;
    let key = IdempotencyKey::fresh();
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(&component, &agent_id, &key, "normal", data_value!())
            .await?
            .into_typed::<String>()?,
        "normal"
    );
    let normal = executor
        .external_invocation_key(&worker.agent_id, &key, "normal")
        .await?;
    wait_for_terminal_work(&executor, &worker, &normal).await?;
    assert!(
        executor
            .attached_agent_status(&worker.agent_id)
            .await?
            .running
            .get(&normal)
            .is_none()
    );
    assert_eq!(cancel_requests(&executor, &worker, &normal).await, 0);
    assert_eq!(is_cancel_requested_calls(&executor, &worker).await?, 4);
    OplogShape::of(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?).assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn moonbit_task_cancellation_drops_rpc_but_only_detaches_handle_observation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(moonbit_backend)] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for observation in [false, true] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let caller_key = agent_key!("MoonbitCancellation", "drop-caller");
        let caller = executor
            .start_agent(&component.id, caller_key.clone())
            .await?;
        let target_key = agent_key!("MoonbitCancellation", "drop-target");
        let target = executor
            .start_agent(&component.id, target_key.clone())
            .await?;
        let gate_index = executor
            .invoke_and_await_agent(&component, &caller_key, "create_gate", data_value!())
            .await?
            .into_typed::<u64>()?;
        let gate = executor
            .promise_id(&caller, OplogIndex::from_u64(gate_index))
            .await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &caller_key,
                &key,
                "drop_await",
                data_value!("drop-target", observation),
            )
            .await?;
        let child = tokio::time::timeout(OUTCOME_TIMEOUT, async {
            loop {
                if let Some(id) = started_invocation(&executor, &target, "wait").await? {
                    return anyhow::Ok(id);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        executor
            .complete_promise(&caller.environment_id, &gate, vec![1])
            .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &caller_key,
                    &key,
                    "drop_await",
                    data_value!("drop-target", observation),
                )
                .await?
                .into_typed::<String>()?,
            "dropped"
        );
        let parent = executor
            .external_invocation_key(&caller.agent_id, &key, "drop_await")
            .await?;
        wait_for_terminal_work(&executor, &caller, &parent).await?;
        assert_eq!(
            executor
                .stored_oplog(&caller.agent_id)
                .await
                .iter()
                .filter(|entry| matches!(
                    entry,
                    OplogEntry::Cancelled {
                        awaited_rpc_binding: Some(_),
                        ..
                    }
                ))
                .count(),
            usize::from(!observation),
            "dropping a handle observation must not arm outbound cancellation"
        );
        if observation {
            assert_eq!(cancel_requests(&executor, &target, &child).await, 0);
            assert!(executor.cancel_invocation(&target, &child).await?);
        }
        assert_eq!(
            wait_for_outcome(&executor, &target, child).await?,
            InvocationLifecycleState::Completed
        );
        assert_eq!(cancel_requests(&executor, &target, &child).await, 1);
        wait_for_terminal_work(&executor, &target, &child).await?;
        for worker in [&caller, &target] {
            OplogShape::of(&executor.get_oplog(worker, OplogIndex::INITIAL).await?)
                .assert_settled();
        }
        drop(executor);
        let executor = start(deps, &context).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &caller_key, "normal", data_value!())
                .await?
                .into_typed::<String>()?,
            "normal"
        );
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &target_key, "normal", data_value!())
                .await?
                .into_typed::<String>()?,
            "normal"
        );
        assert_eq!(cancel_requests(&executor, &target, &child).await, 1);
        assert_eq!(
            executor.stored_oplog(&target.agent_id).await.iter().filter(|entry| matches!(entry,
                OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == &child
            )).count(),
            1
        );
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn go_context_drops_awaits_without_restoring_consumed_inputs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent_id = agent_key!("GoCancellation", "ownership-caller");
    let worker = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    for (method, expected) in [("normal", "normal"), ("ownership", "ownership-preserved")] {
        let key = IdempotencyKey::fresh();
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(&component, &agent_id, &key, method, data_value!())
                .await?
                .into_typed::<String>()?,
            expected
        );
        let id = executor
            .external_invocation_key(&worker.agent_id, &key, method)
            .await?;
        wait_for_settled(&executor, &worker, &id).await?;
    }
    for kind in ["typed", "reflected", "dynamic"] {
        let name = format!("callee-{kind}");
        let target = executor
            .start_agent(&component.id, agent_key!("GoCancellation", name.clone()))
            .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &agent_id, "call", data_value!(name, kind))
                .await?
                .into_typed::<String>()?,
            "dropped-await"
        );
        let child = started_invocation(&executor, &target, "wait")
            .await?
            .expect("the call reached the callee");
        assert_eq!(
            wait_for_outcome(&executor, &target, child).await?,
            InvocationLifecycleState::Completed
        );
        assert_eq!(cancel_requests(&executor, &target, &child).await, 1);
    }
    for local in [true, false] {
        let name = format!("input-target-{local}");
        let target = executor
            .start_agent(&component.id, agent_key!("GoCancellation", name.clone()))
            .await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &agent_id,
                &key,
                "input-cancellation",
                data_value!(name.clone(), local),
            )
            .await?;
        let child = tokio::time::timeout(OUTCOME_TIMEOUT, async {
            loop {
                if let Some(id) = started_invocation(&executor, &target, "resources").await? {
                    return anyhow::Ok(id);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        if !local {
            assert!(executor.cancel_invocation(&target, &child).await?);
        }
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent_id,
                    &key,
                    "input-cancellation",
                    data_value!(name, local)
                )
                .await?
                .into_typed::<String>()?,
            "consumed-input-stayed-moved"
        );
        assert_eq!(
            wait_for_outcome(&executor, &target, child).await?,
            InvocationLifecycleState::Cancelled
        );
        assert_eq!(cancel_requests(&executor, &target, &child).await, 1);
        let id = executor
            .external_invocation_key(&worker.agent_id, &key, "input-cancellation")
            .await?;
        wait_for_settled(&executor, &worker, &id).await?;
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn go_producer_keeps_its_context_after_returning_the_stream(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    sdk_producer_keeps_its_context_after_returning_the_stream(
        last_unique_id,
        deps,
        fixture,
        "GoCancellation",
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn moonbit_producer_keeps_its_context_after_returning_the_stream(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[dimension(moonbit_backend)] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    sdk_producer_keeps_its_context_after_returning_the_stream(
        last_unique_id,
        deps,
        fixture,
        "MoonbitCancellation",
    )
    .await
}

async fn sdk_producer_keeps_its_context_after_returning_the_stream(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    agent_type: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller = agent_key!(agent_type, "stream-reader");
    executor.start_agent(&component.id, caller.clone()).await?;
    let producer_key = agent_key!(agent_type, "producer");
    let producer = executor
        .start_agent(&component.id, producer_key.clone())
        .await?;
    let call = {
        let executor = executor.clone();
        let component = component.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &caller, "read", data_value!("producer"))
                .await
        })
    };
    let id = tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            if let Some(id) = started_invocation(&executor, &producer, "produce").await? {
                let history = executor.stored_oplog(&producer.agent_id).await;
                let returned = history.iter().any(|entry| matches!(entry, OplogEntry::AgentInvocationReturned { invocation_id, .. } if *invocation_id == id));
                let yielded = history.iter().any(|entry| matches!(entry, OplogEntry::StreamItems { .. }));
                if returned && yielded {
                    assert!(!history.iter().any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { invocation_id, .. } if *invocation_id == id)));
                    return anyhow::Ok(id);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await??;
    assert!(executor.cancel_invocation(&producer, &id).await?);
    assert_eq!(
        tokio::time::timeout(OUTCOME_TIMEOUT, call)
            .await???
            .into_typed::<String>()?,
        "31|failed"
    );
    wait_for_finished(&executor, &producer, &id).await?;
    let history = executor.stored_oplog(&producer.agent_id).await;
    assert!(history.iter().any(|entry| matches!(entry,
        OplogEntry::AgentInvocationFinished { invocation_id, awaits_settlement: false, .. }
            if *invocation_id == id)));
    assert!(
        executor
            .attached_agent_status(&producer.agent_id)
            .await?
            .running
            .get(&id)
            .is_none()
    );
    assert_eq!(cancel_requests(&executor, &producer, &id).await, 1);
    assert_eq!(
        wait_for_outcome(&executor, &producer, id).await?,
        InvocationLifecycleState::Completed
    );
    drop(executor);
    let executor = start(deps, &context).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &producer_key, "normal", data_value!())
            .await?
            .into_typed::<String>()?,
        "normal"
    );
    assert_eq!(cancel_requests(&executor, &producer, &id).await, 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn sdk_cancellation_is_isolated_and_settles_with_a_sibling_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] ts_component: &PrecompiledComponent,
    #[tagged_as("tool_streaming_scala")] scala_component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    for (fixture, probe, serial_control) in [
        (ts_component, "TsCancellationProbe", "TsBlockingAgent"),
        (scala_component, "ScalaCancellationProbe", "ScalaIdleProbe"),
    ] {
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        for (name, serial) in [(probe, false), (serial_control, true)] {
            let declaration = component
                .metadata
                .agent_types
                .iter()
                .find(|agent| agent.declaration.type_name.0 == name)
                .ok_or_else(|| anyhow!("missing probe declaration {name}"))?;
            assert_eq!(declaration.declaration.serial, serial);
        }
        let key = agent_key!(probe, "overlapping-cancellation");
        let worker = executor.start_agent(&component.id, key.clone()).await?;
        let mut invocations = Vec::new();
        for label in ["A", "B"] {
            let request = IdempotencyKey::fresh();
            executor
                .invoke_agent_with_key(
                    &component,
                    &key,
                    &request,
                    "waitForCancellation",
                    data_value!(label),
                )
                .await?;
            let invocation = executor
                .external_invocation_key(&worker.agent_id, &request, "waitForCancellation")
                .await?;
            wait_until_started(&executor, &worker, &invocation).await?;
            invocations.push(invocation);
        }
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            loop {
                let entered = executor
                    .invoke_and_await_agent(&component, &key, "entered", data_value!())
                    .await?
                    .into_typed::<Vec<String>>()?;
                if entered == ["A", "B"] {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| anyhow!("both SDK handlers did not register their signals"))??;
        let [a, b] = invocations.as_slice() else {
            unreachable!()
        };
        assert!(executor.cancel_invocation(&worker, a).await?);
        assert_eq!(
            wait_for_outcome(&executor, &worker, *a).await?,
            InvocationLifecycleState::Completed
        );
        wait_for_settled(&executor, &worker, a).await?;

        let sibling = executor
            .get_invocation(&worker.agent_id, worker.environment_id, *b)
            .await?
            .map_err(|error| anyhow!("{error:?}"))?
            .ok_or_else(|| anyhow!("missing sibling invocation"))?;
        assert_eq!(
            InvocationLifecycleState::try_from(sibling.state)?,
            InvocationLifecycleState::Running
        );
        let history = executor.stored_oplog(&worker.agent_id).await;
        assert!(!history.iter().any(|entry| matches!(entry,
            OplogEntry::InvocationCancelRequested { invocation_id, .. }
            | OplogEntry::AgentInvocationFinished { invocation_id, .. }
            | OplogEntry::AgentInvocationFailed { invocation_id, .. }
            | OplogEntry::AgentInvocationSettled { invocation_id, .. } if invocation_id == b)));
        assert!(executor.cancel_invocation(&worker, b).await?);
        assert_eq!(
            wait_for_outcome(&executor, &worker, *b).await?,
            InvocationLifecycleState::Completed
        );
        wait_for_settled(&executor, &worker, b).await?;
        let completed = executor
            .invoke_and_await_agent(&component, &key, "completed", data_value!())
            .await?
            .into_typed::<Vec<String>>()?;
        assert_eq!(completed, vec!["A".to_string(), "B".to_string()]);
        let history = executor.stored_oplog(&worker.agent_id).await;
        for invocation in [a, b] {
            assert_eq!(cancel_requests(&executor, &worker, invocation).await, 1);
            assert_eq!(history.iter().filter(|entry| matches!(entry,
                OplogEntry::AgentInvocationStarted { invocation_id, .. } if invocation_id == invocation)).count(), 1);
            assert_eq!(history.iter().filter(|entry| matches!(entry,
                OplogEntry::AgentInvocationFinished { invocation_id, .. } if invocation_id == invocation)).count(), 1);
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn sdk_producers_keep_the_returning_invocations_signal_after_the_result(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] ts_component: &PrecompiledComponent,
    #[tagged_as("tool_streaming_scala")] scala_component: &PrecompiledComponent,
    #[tagged_as("custom_durability_effect")] effect_component: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    for (fixture, caller_type, target_type, count_method) in [
        (
            ts_component,
            "TsCancelTester",
            "TsBlockingAgent",
            "getCompletedCount",
        ),
        (
            scala_component,
            "ScalaCustomDurability",
            "ScalaCustomDurability",
            "completedCount",
        ),
        (
            effect_component,
            "EffectCustomDurability",
            "EffectCustomDurability",
            "finalizerCount",
        ),
    ] {
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        for (outcome, expected) in [
            ("cancelled", "31|failed"),
            ("completed", "31,79|completed"),
            ("failed", "31|failed"),
        ] {
            if target_type == "EffectCustomDurability" && outcome != "cancelled" {
                continue;
            }
            let name = format!("post-return-{outcome}");
            let caller = agent_key!(caller_type, format!("caller-{name}"));
            executor.start_agent(&component.id, caller.clone()).await?;
            let target_key = agent_key!(target_type, name.clone());
            let target = executor
                .start_agent(&component.id, target_key.clone())
                .await?;
            let call = {
                let executor = executor.clone();
                let component = component.clone();
                tokio::spawn(async move {
                    executor
                        .invoke_and_await_agent(
                            &component,
                            &caller,
                            "readCancellingStream",
                            data_value!(name, outcome),
                        )
                        .await
                })
            };
            let invocation = tokio::time::timeout(OUTCOME_TIMEOUT, async {
                loop {
                    if let Some(invocation) = started_invocation(&executor, &target, "produceOnCancellation").await? {
                        let history = executor.stored_oplog(&target.agent_id).await;
                        if let Some(result) = history.iter().find_map(|entry| match entry {
                            OplogEntry::AgentInvocationReturned { invocation_id, result, .. }
                                if *invocation_id == invocation => Some(result.clone()),
                            _ => None,
                        }) {
                            let returned = executor.stored_payload(&target.agent_id, result).await?;
                            assert_eq!(returned.stream_bindings.len(), 1);
                            let StreamRecordReference::Local(stream_id) = returned.stream_bindings[0].source else {
                                anyhow::bail!("the producer returned a foreign stream");
                            };
                            for entry in &history {
                                if let OplogEntry::StreamItems { record, .. } = entry {
                                    let record = executor.stored_payload(&target.agent_id, record.clone()).await?;
                                    if record.stream_id != stream_id { continue; }
                                    let StreamItemsPayload::Values(values) = record.payload else {
                                        anyhow::bail!("the producer returned packed bytes");
                                    };
                                    let prefix = values.iter().map(|encoded| {
                                        SchemaValue::try_from(golem_schema::proto::golem::schema::SchemaValue::decode(encoded.as_slice())?)
                                            .map_err(anyhow::Error::msg)
                                    }).collect::<anyhow::Result<Vec<_>>>()?;
                                    let expected_prefix = if target_type == "ScalaCustomDurability" {
                                        SchemaValue::String("31".to_string())
                                    } else {
                                        SchemaValue::U32(31)
                                    };
                                    assert_eq!(prefix, vec![expected_prefix]);
                                    assert!(!history.iter().any(|entry| matches!(entry,
                                        OplogEntry::AgentInvocationFinished { invocation_id, .. } if *invocation_id == invocation)));
                                    assert!(!history.iter().any(|entry| is_settlement_of(entry, &invocation)));
                                    return anyhow::Ok(invocation);
                                }
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.map_err(|_| anyhow!("producer did not yield after returning: {target_type}, {outcome}"));
            let invocation = match invocation {
                Ok(result) => result?,
                Err(error) => {
                    let history = executor.stored_oplog(&target.agent_id).await;
                    return Err(error.context(format!(
                        "target history: {history:#?}; caller finished: {}",
                        call.is_finished()
                    )));
                }
            };
            assert!(executor.cancel_invocation(&target, &invocation).await?);
            assert_eq!(
                tokio::time::timeout(OUTCOME_TIMEOUT, call)
                    .await???
                    .into_typed::<String>()?,
                expected
            );
            wait_for_finished(&executor, &target, &invocation).await?;
            let history = executor.stored_oplog(&target.agent_id).await;
            assert!(history.iter().any(|entry| matches!(entry,
                OplogEntry::AgentInvocationFinished {
                    invocation_id,
                    result: golem_common::model::oplog::FinishedResult::Returned(_),
                    awaits_settlement: false,
                    ..
                } if *invocation_id == invocation
            )));
            assert_eq!(
                wait_for_outcome(&executor, &target, invocation).await?,
                InvocationLifecycleState::Completed
            );
            assert_eq!(cancel_requests(&executor, &target, &invocation).await, 1);
            let count = executor
                .invoke_and_await_agent(&component, &target_key, count_method, data_value!())
                .await?;
            if target_type == "ScalaCustomDurability" {
                assert_eq!(count.into_typed::<i32>()?, 1);
            } else {
                assert_eq!(count.into_typed::<f64>()?, 1.0);
            }
        }
    }
    Ok(())
}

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

/// The invocation waits for nothing but its cancel request, so only that wait can stop the
/// instance when the agent suspends, and only that wait can take the replay live after the resume,
/// also when the invocation recorded a call before it.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn an_agent_that_waits_only_for_a_cancel_request_suspends_and_resumes_for_it(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| {
            config.suspend.suspend_after = Duration::from_secs(1);
            config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    for (method, input) in [
        ("await_cancel_request", data_value!()),
        ("sleep_sync_then_await_cancel", data_value!(10u64)),
    ] {
        let agent_id = agent_key!("RpcBlockingCounter", format!("idiom-lone-wait-{method}"));
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(&component, &agent_id, &key, method, input)
            .await?;
        let invocation_id = executor
            .external_invocation_key(&worker_id.agent_id, &key, method)
            .await?;

        executor
            .wait_for_status(&worker_id, AgentStatus::Suspended, OUTCOME_TIMEOUT)
            .await?;
        assert!(
            executor
                .cancel_invocation(&worker_id, &invocation_id)
                .await?
        );

        assert_eq!(
            wait_for_outcome(&executor, &worker_id, invocation_id).await?,
            InvocationLifecycleState::Completed
        );
        let oplog = executor.stored_oplog(&worker_id.agent_id).await;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry, OplogEntry::Suspend { .. }))
                .count(),
            1
        );
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry, OplogEntry::Error { .. })),
            "the suspension and the resume must not use a retry"
        );
    }
    executor.release().await?;
    Ok(())
}

/// An agent of the hop fixture whose invocation leaves a task that waits for its cancel request.
struct WatchingAgent {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    key: ParsedAgentKey,
    id: OwnedAgentId,
}

impl WatchingAgent {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        agent_sdk_rust: &PrecompiledComponent,
        agent_type: &str,
    ) -> anyhow::Result<Self> {
        let executor = start(deps, context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
        let key = agent_key!(agent_type, format!("{}-watcher", context.redis_prefix()));
        let id = executor.start_agent(&component.id, key.clone()).await?;
        Ok(Self {
            executor,
            component,
            key,
            id,
        })
    }

    async fn restart(
        self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
    ) -> anyhow::Result<Self> {
        drop(self.executor);
        Ok(Self {
            executor: start(deps, context).await?,
            ..self
        })
    }

    async fn create_release(&self) -> anyhow::Result<PromiseId> {
        self.executor
            .invoke_and_await_agent(&self.component, &self.key, "create_release", data_value!())
            .await?
            .into_typed()
    }

    /// Starts the invocation that leaves the waiting task, and returns its ID.
    async fn leave_watcher(
        &self,
        before: Option<PromiseId>,
        beside: Option<PromiseId>,
    ) -> anyhow::Result<InvocationId> {
        let request = IdempotencyKey::fresh();
        let method = "leave_cancel_watcher";
        self.executor
            .invoke_agent_with_key(
                &self.component,
                &self.key,
                &request,
                method,
                data_value!(before, beside),
            )
            .await?;
        let invocation = self
            .executor
            .external_invocation_key(&self.id.agent_id, &request, method)
            .await?;
        wait_until_started(&self.executor, &self.id, &invocation).await?;
        Ok(invocation)
    }

    async fn outcomes(&self) -> anyhow::Result<Vec<String>> {
        tokio::time::timeout(
            OUTCOME_TIMEOUT,
            self.executor.invoke_and_await_agent(
                &self.component,
                &self.key,
                "outcomes",
                data_value!(),
            ),
        )
        .await
        .map_err(|_| anyhow!("the next invocation did not run"))??
        .into_typed()
    }

    /// Checks that the request reached the task once, before the invocation settled.
    async fn assert_delivered_before_settlement(&self, invocation: &InvocationId) {
        let oplog = self.executor.stored_oplog(&self.id.agent_id).await;
        let deliveries = oplog
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                matches!(entry, OplogEntry::InvocationCancelDelivered { invocation_id, .. }
                    if invocation_id == invocation)
            })
            .map(|(position, _)| position)
            .collect::<Vec<_>>();
        let settled = oplog
            .iter()
            .position(|entry| is_settlement_of(entry, invocation))
            .expect("the invocation settled");
        assert_eq!(deliveries.len(), 1);
        assert!(deliveries[0] < settled);
    }
}

/// The wait for a cancel request is passive: the invocation settles beside it, the agent runs its
/// next invocation, and replay does the same.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_task_that_waits_only_for_a_cancel_request_does_not_hold_back_the_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for agent_type in ["SerialHop", "SharedHop"] {
        let context = TestContext::new(last_unique_id);
        let agent = WatchingAgent::start(deps, &context, agent_sdk_rust, agent_type).await?;
        let invocation = agent.leave_watcher(None, None).await?;
        wait_for_settled(&agent.executor, &agent.id, &invocation).await?;
        assert_eq!(agent.outcomes().await?, Vec::<String>::new());

        let agent = agent.restart(deps, &context).await?;
        assert_eq!(agent.outcomes().await?, Vec::<String>::new());
        assert!(
            !agent
                .executor
                .cancel_invocation(&agent.id, &invocation)
                .await?
        );
    }
    Ok(())
}

/// A method that returns a stream settles at its terminal. A cancel request that commits after the
/// method's own work ended and before the terminal reaches no guest code, and the resident agent
/// still holds it when the Store is rebuilt. Replay then must end the method at its recorded
/// terminal, although a task of it waits for the request.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_cancel_request_beside_the_terminal_of_a_stream_method_does_not_hold_back_replay(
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
    let name = context.redis_prefix();
    let tally = agent_key!("SharedTally", name.clone());
    let id = executor.start_agent(&component.id, tally.clone()).await?;
    let release: PromiseId = executor
        .invoke_and_await_agent(&component, &tally, "create_release", data_value!())
        .await?
        .into_typed()?;

    let mut terminal = executor
        .gate_next_invocation_finished_append(&id.agent_id)
        .await;
    let collected = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let caller = agent_key!("SharedTallyStreamCaller", name.clone());
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &caller,
                    "collect_count_beside_cancel_watcher",
                    data_value!(name, 2u64),
                )
                .await
        }
    });
    tokio::time::timeout(OUTCOME_TIMEOUT, terminal.entered()).await?;
    let invocation = started_invocation(&executor, &id, "count_beside_cancel_watcher")
        .await?
        .expect("the stream method started");
    assert!(executor.cancel_invocation(&id, &invocation).await?);
    terminal.release();
    assert_eq!(
        tokio::time::timeout(OUTCOME_TIMEOUT, collected)
            .await???
            .into_typed::<Vec<u64>>()?,
        vec![1, 2]
    );
    wait_for_finished(&executor, &id, &invocation).await?;

    let oplog = executor.stored_oplog(&id.agent_id).await;
    let requested = oplog
        .iter()
        .position(|entry| {
            matches!(entry, OplogEntry::InvocationCancelRequested { invocation_id, .. }
                if *invocation_id == invocation)
        })
        .expect("the request is recorded");
    let finished = oplog
        .iter()
        .position(|entry| {
            matches!(entry, OplogEntry::AgentInvocationFinished {
                invocation_id, awaits_settlement: false, ..
            } if *invocation_id == invocation)
        })
        .expect("the method settles at its terminal");
    assert!(requested < finished);
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry, OplogEntry::InvocationCancelDelivered { .. }))
    );

    // A crash rebuilds the Store only while an invocation runs.
    let adding = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &tally,
                    "add_when_released",
                    data_value!(Some(release), 5u64),
                )
                .await
        }
    });
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while started_invocation(&executor, &id, "add_when_released")
            .await?
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    executor.simulated_crash(&id).await?;
    executor
        .complete_promise(&context.default_environment_id, &release, vec![1])
        .await?;
    let total = tokio::time::timeout(OUTCOME_TIMEOUT, adding)
        .await
        .map_err(|_| anyhow!("replay did not end the stream method"))???;
    assert_eq!(total.into_typed::<u64>()?, 7);
    Ok(())
}

/// Background work that waits for a promise keeps the invocation open after its result, so a
/// cancel request still reaches the work.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_cancel_request_after_the_result_reaches_the_background_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for agent_type in ["SerialHop", "SharedHop"] {
        let context = TestContext::new(last_unique_id);
        let agent = WatchingAgent::start(deps, &context, agent_sdk_rust, agent_type).await?;
        let beside = agent.create_release().await?;
        let invocation = agent.leave_watcher(None, Some(beside)).await?;
        wait_for_finished(&agent.executor, &agent.id, &invocation).await?;
        assert!(
            agent
                .executor
                .cancel_invocation(&agent.id, &invocation)
                .await?
        );
        wait_for_settled(&agent.executor, &agent.id, &invocation).await?;
        agent.assert_delivered_before_settlement(&invocation).await;
        assert_eq!(agent.outcomes().await?, vec!["cancelled"]);

        let agent = agent.restart(deps, &context).await?;
        assert_eq!(agent.outcomes().await?, vec!["cancelled"]);
    }
    Ok(())
}

/// The request is committed before the task begins to wait for it, and the task then waits for
/// nothing else. The request must reach the task before the invocation settles, live and in
/// replay.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_committed_cancel_request_reaches_a_passive_wait_before_the_settlement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    for agent_type in ["SerialHop", "SharedHop"] {
        let context = TestContext::new(last_unique_id);
        let agent = WatchingAgent::start(deps, &context, agent_sdk_rust, agent_type).await?;
        let before = agent.create_release().await?;
        let invocation = agent.leave_watcher(Some(before.clone()), None).await?;
        assert!(
            agent
                .executor
                .cancel_invocation(&agent.id, &invocation)
                .await?
        );
        agent
            .executor
            .complete_promise(&context.default_environment_id, &before, vec![1])
            .await?;
        wait_for_settled(&agent.executor, &agent.id, &invocation).await?;
        agent.assert_delivered_before_settlement(&invocation).await;
        assert_eq!(agent.outcomes().await?, vec!["cancelled"]);

        let agent = agent.restart(deps, &context).await?;
        assert_eq!(agent.outcomes().await?, vec!["cancelled"]);
        agent.assert_delivered_before_settlement(&invocation).await;
    }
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

/// A leaves a task that waits on in-guest state, and settles. B waits for its own cancel request,
/// wakes the task and keeps running. The task still belongs to A (1.2 Rules 8 and 18), so it
/// observes no request, neither by asking nor through the cancel future. A restart replays it.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_request_to_the_waking_invocation_does_not_reach_a_task_of_a_settled_one(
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
    let agent_id = agent_key!("SharedTally", "idiom-late-task");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "leave_worker",
            data_value!("read-cancel", ""),
        )
        .await?;

    let key_b = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key_b,
            "wake_after_cancel",
            data_value!(),
        )
        .await?;
    let invocation_b = executor
        .external_invocation_key(&worker_id.agent_id, &key_b, "wake_after_cancel")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_b).await?;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_b)
            .await?
    );
    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_b).await?,
        InvocationLifecycleState::Completed,
        "B wakes the task only after its own request reached it"
    );

    let task_reports = async |executor: &TestWorkerExecutor| {
        executor
            .invoke_and_await_agent(&component, &agent_id, "probe_reports", data_value!())
            .await?
            .into_typed::<Vec<String>>()
    };
    let no_request = vec!["requested=false delivered=false".to_string()];
    assert_eq!(task_reports(&executor).await?, no_request);

    drop(executor);
    let executor = start(deps, &context).await?;
    assert_eq!(task_reports(&executor).await?, no_request);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// Runs A, which leaves a task that waits on in-guest state, and requests its cancellation before
/// its result is recorded. A ignores the request and settles, and no future of the cancel request
/// waits. The task reads the request only when it is woken.
async fn settle_cancelled_with_a_parked_reader(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let mut result = executor
        .gate_next_invocation_finished_append(&worker_id.agent_id)
        .await;
    let leaving = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "leave_worker",
                    data_value!("read-cancel", ""),
                )
                .await
        }
    });
    tokio::time::timeout(OUTCOME_TIMEOUT, result.entered()).await?;
    let invocation = started_invocation(executor, worker_id, "leave_worker")
        .await?
        .expect("A started");
    assert!(executor.cancel_invocation(worker_id, &invocation).await?);
    result.release();
    tokio::time::timeout(OUTCOME_TIMEOUT, leaving).await???;
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while !executor
            .stored_oplog(&worker_id.agent_id)
            .await
            .iter()
            .any(|entry| {
                matches!(entry, OplogEntry::AgentInvocationSettled { invocation_id, .. }
                    if *invocation_id == invocation)
            })
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("A did not settle"))
}

/// What the woken `read-cancel` tasks of the agent reported, once one did.
async fn wait_for_probe_reports(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<Vec<String>> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            let reports = executor
                .invoke_and_await_agent(component, agent_id, "probe_reports", data_value!())
                .await?
                .into_typed::<Vec<String>>()?;
            if !reports.is_empty() {
                break anyhow::Ok(reports);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the woken task reported nothing"))?
}

/// A is asked to cancel, ignores the request and settles. Its task still belongs to A, so its first
/// read after the settlement observes the request. The future no longer resolves.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_late_task_of_a_cancelled_invocation_reads_its_request(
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
    let agent_id = agent_key!("SharedTally", "idiom-late-read");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    settle_cancelled_with_a_parked_reader(&executor, &component, &agent_id, &worker_id).await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "wake_waiters", data_value!())
        .await?;

    assert_eq!(
        wait_for_probe_reports(&executor, &component, &agent_id).await?,
        ["requested=true delivered=false"]
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// The task of the settled A reads the request of A also when B, which wakes it, got a cancel
/// request of its own since.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_late_task_of_a_cancelled_invocation_reads_its_request_after_another_cancellation(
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
    let agent_id = agent_key!("SharedTally", "idiom-late-read-other-cancel");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    settle_cancelled_with_a_parked_reader(&executor, &component, &agent_id, &worker_id).await?;

    let key_b = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &key_b,
            "wake_after_cancel",
            data_value!(),
        )
        .await?;
    let invocation_b = executor
        .external_invocation_key(&worker_id.agent_id, &key_b, "wake_after_cancel")
        .await?;
    wait_until_started(&executor, &worker_id, &invocation_b).await?;
    assert!(
        executor
            .cancel_invocation(&worker_id, &invocation_b)
            .await?
    );
    assert_eq!(
        wait_for_outcome(&executor, &worker_id, invocation_b).await?,
        InvocationLifecycleState::Completed
    );

    assert_eq!(
        wait_for_probe_reports(&executor, &component, &agent_id).await?,
        ["requested=true delivered=false"]
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// The executor restarts after A settled and before its task is woken. Replay leaves the task
/// parked again, and its first read is live and observes the request of A.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_late_task_of_a_cancelled_invocation_reads_its_request_after_a_restart(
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
    let agent_id = agent_key!("SharedTally", "idiom-late-read-restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    settle_cancelled_with_a_parked_reader(&executor, &component, &agent_id, &worker_id).await?;

    drop(executor);
    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "wake_waiters", data_value!())
        .await?;

    assert_eq!(
        wait_for_probe_reports(&executor, &component, &agent_id).await?,
        ["requested=true delivered=false"]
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

/// A cancel request of the caller's invocation reaches its code, which drops its awaited call
/// to the counter; the drop passes the request on, so the counter's invocation ends cancelled
/// too, after its first addition only.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_request_passes_through_a_dropped_call_to_its_callee(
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
    let callee_id = agent_key!("RpcBlockingCounter", "idiom-forward-callee");
    let callee = executor
        .start_agent(&component.id, callee_id.clone())
        .await?;
    let caller_id = agent_key!("CancelTester", "idiom-forward-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let promise = create_promise(&executor, &component, &callee_id).await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &caller_id,
            &key,
            "forward_cancel",
            crate::raw_params(vec![
                "idiom-forward-callee".to_string().to_value(),
                promise.clone(),
                6u64.to_value(),
            ]),
        )
        .await?;
    let caller_invocation = executor
        .external_invocation_key(&caller.agent_id, &key, "forward_cancel")
        .await?;
    let callee_invocation = wait_for_started_call(&executor, &callee).await?;
    assert!(
        executor
            .cancel_invocation(&caller, &caller_invocation)
            .await?
    );

    assert_eq!(
        wait_for_outcome(&executor, &caller, caller_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        wait_for_outcome(&executor, &callee, callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        get_value(&executor, &component, &callee_id).await?,
        6,
        "the callee stopped before its second addition"
    );
    assert_eq!(
        cancel_requests(&executor, &callee, &callee_invocation).await,
        1
    );
    Ok(())
}

/// A committed drop intent lets the caller settle while the target's cancel request is held.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn the_caller_settles_after_the_drop_intent_commits_without_the_target_answer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let dropped = drop_cooperative_call(&executor, &component, "idiom-held", &held).await?;

    wait_for_finished(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    assert!(
        executor
            .stored_oplog(&dropped.caller.agent_id)
            .await
            .iter()
            .any(|entry| matches!(
                entry,
                OplogEntry::Cancelled {
                    awaited_rpc_binding: Some(_),
                    ..
                }
            )),
        "the caller settled without a committed outbound cancellation intent"
    );
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        0
    );

    held.release();
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    assert_eq!(
        get_value(&executor, &component, &dropped.callee_key).await?,
        4,
        "the callee stopped before its second addition"
    );
    assert_eq!(held.count(), 1);
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        1
    );
    Ok(())
}

/// The caller drops an awaited call that is bound but not yet reserved at its target. The drop
/// still carries the binding, and its acknowledgement leaves nothing of the call in the status.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_call_dropped_during_its_reservation_cancels_through_its_binding(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    held.release();
    held.hold_next_reservation();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let callee_name = "idiom-reserving-callee";
    let callee_key = agent_key!("RpcBlockingCounter", callee_name);
    executor
        .start_agent(&component.id, callee_key.clone())
        .await?;
    let caller_key = agent_key!("CancelTester", "idiom-reserving-caller");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let promise = create_promise(&executor, &component, &callee_key).await?;
    let drop_after = create_promise(&executor, &component, &caller_key).await?;

    executor
        .invoke_agent_with_key(
            &component,
            &caller_key,
            &IdempotencyKey::fresh(),
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                callee_name.to_string().to_value(),
                promise,
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while !held.has_held_reservation() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    executor
        .complete_promise(&caller.environment_id, &promise_id(&drop_after), vec![1])
        .await?;

    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while cancel_ack_count(&executor, &caller).await.unwrap() != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the drop recorded no cancellation intent for its binding"))?;
    let status = executor.attached_agent_status(&caller.agent_id).await?;
    assert!(status.awaited_rpc.bindings.is_empty());
    assert!(status.awaited_rpc.pending_cancellations.is_empty());
    assert_eq!(
        get_value(&executor, &component, &callee_key).await?,
        0,
        "the call was never dispatched"
    );
    Ok(())
}

/// The caller drops an awaited call, and its shard moves while the drop's `Cancelled` waits to be
/// appended. With no buffered entries allowed, the append itself commits and meets the fence, and
/// the caller leaves this executor instead of staying resident as a stale writer.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_fenced_append_of_a_dropped_call_retires_the_caller(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.max_operations_before_commit = 0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let callee_key = agent_key!("RpcBlockingCounter", "fenced-drop-callee");
    let callee = executor
        .start_agent(&component.id, callee_key.clone())
        .await?;
    let caller_key = agent_key!("CancelTester", "fenced-drop-caller");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let promise = create_promise(&executor, &component, &callee_key).await?;
    let drop_after = create_promise(&executor, &component, &caller_key).await?;
    executor
        .invoke_agent_with_key(
            &component,
            &caller_key,
            &IdempotencyKey::fresh(),
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                "fenced-drop-callee".to_value(),
                promise,
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    wait_for_started_call(&executor, &callee).await?;
    let mut drop_append = executor
        .gate_before_next_append(&caller.agent_id, |entry| {
            matches!(
                entry,
                OplogEntry::Cancelled {
                    awaited_rpc_binding: Some(_),
                    ..
                }
            )
        })
        .await;
    executor
        .complete_promise(&caller.environment_id, &promise_id(&drop_after), vec![1])
        .await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, drop_append.entered()).await?;

    take_agent_oplog_over_at_epoch(deps, &context, &caller, 1).await?;
    drop_append.release();

    spin_until(OUTCOME_TIMEOUT, "the fenced caller to retire", || async {
        Ok(if executor.worker_is_cached(&caller).await {
            Err("the caller is cached".to_string())
        } else {
            Ok(())
        })
    })
    .await?;
    assert!(
        !executor
            .stored_oplog(&caller.agent_id)
            .await
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Cancelled { .. })),
        "the stale writer stored no drop"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_replay_opening_dropped_before_session_construction_commits_its_intent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor_test_utils::ReplayAdmissionStage;

    for teardown in [false, true] {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                configure: Some(Arc::new(|config| {
                    config.oplog.max_operations_before_commit = u64::MAX
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_rpc_rust)
            .store()
            .await?;
        let callee_key = agent_key!("RpcBlockingCounter", "opening-drop-callee");
        let callee = executor
            .start_agent(&component.id, callee_key.clone())
            .await?;
        let caller_key = agent_key!("CancelTester", "opening-drop-caller");
        let caller = executor
            .start_agent(&component.id, caller_key.clone())
            .await?;
        let promise = create_promise(&executor, &component, &callee_key).await?;
        let drop_after = create_promise(&executor, &component, &caller_key).await?;
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &caller_key,
                &key,
                "drop_cooperative_call_when_released",
                crate::raw_params(vec![
                    "opening-drop-callee".to_value(),
                    promise,
                    4u64.to_value(),
                    drop_after.clone(),
                ]),
            )
            .await?;
        let caller_invocation = executor
            .external_invocation_key(
                &caller.agent_id,
                &key,
                "drop_cooperative_call_when_released",
            )
            .await?;
        let callee_invocation = wait_for_started_call(&executor, &callee).await?;
        let mut terminal = executor
            .gate_before_next_oplog_commit(&caller.agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::Cancelled {
                        awaited_rpc_binding: Some(_),
                        ..
                    }
                )
            })
            .await;
        executor
            .complete_promise(&caller.environment_id, &promise_id(&drop_after), vec![1])
            .await?;
        tokio::time::timeout(OUTCOME_TIMEOUT, terminal.entered()).await?;
        assert!(
            !executor
                .stored_oplog(&caller.agent_id)
                .await
                .iter()
                .any(|entry| matches!(entry, OplogEntry::Cancelled { .. }))
        );
        terminal.abort();
        drop(executor);
        // The refused commit ends the state actor of the lost executor with a panic. Only the
        // first drain of that executor reports it: this one, or the one of its own shutdown.
        if let Err(failure) = context.wait_for_shut_down_executors().await {
            assert!(is_abandoned_checkpoint(&failure), "{failure:#}");
        }

        let held = HeldCancels::default();
        let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
        let mut opening = executor.gate_next_replay_access_admission(
            &caller.agent_id,
            "invoke_and_await",
            ReplayAdmissionStage::AfterStart,
        );
        // This checkpoint is called only after the guest has destroyed the opening future.
        let mut checkpoint = executor.gate_next_replay_access_admission(
            &caller.agent_id,
            "wait-until",
            ReplayAdmissionStage::BeforeScope,
        );
        let resume = create_promise(&executor, &component, &caller_key);
        let release = async {
            tokio::time::timeout(OUTCOME_TIMEOUT, opening.entered()).await?;
            tokio::time::timeout(OUTCOME_TIMEOUT, checkpoint.entered()).await?;
            assert_eq!(held.count(), 0);
            if teardown {
                // This API waits for retirement, including Store disposal, while the opening
                // remains held. Signalling an interrupt alone would race the drop cleanup.
                tokio::time::timeout(OUTCOME_TIMEOUT, executor.interrupt(&caller)).await??;
            }
            opening.release();
            checkpoint.release();
            if !teardown {
                wait_for_settled(&executor, &caller, &caller_invocation).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (resumed, released) = tokio::join!(resume, release);
        released?;
        if teardown {
            assert!(resumed.is_err());
            assert!(
                !executor
                    .stored_oplog(&caller.agent_id)
                    .await
                    .iter()
                    .any(|entry| matches!(entry, OplogEntry::Cancelled { .. }))
            );
            assert_eq!(held.count(), 0);
            continue;
        }
        resumed?;
        let entries = executor.stored_oplog(&caller.agent_id).await;
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    entry,
                    OplogEntry::Cancelled {
                        awaited_rpc_binding: Some(_),
                        ..
                    }
                ))
                .count(),
            1
        );
        assert_eq!(
            executor
                .attached_agent_status(&caller.agent_id)
                .await?
                .awaited_rpc
                .pending_cancellations
                .len(),
            1
        );
        assert_eq!(
            cancel_requests(&executor, &callee, &callee_invocation).await,
            0
        );
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            while held.count() == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        held.release();
        assert_eq!(
            wait_for_outcome(&executor, &callee, callee_invocation).await?,
            InvocationLifecycleState::Cancelled
        );
        assert_eq!(
            cancel_requests(&executor, &callee, &callee_invocation).await,
            1
        );
        assert_eq!(get_value(&executor, &component, &callee_key).await?, 4);
    }
    Ok(())
}

/// Caller settlement and repeated process loss do not end the outbound cancellation obligation.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_settled_callers_drop_is_recovered_without_a_store_after_two_restarts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let callee_key = agent_key!("RpcBlockingCounter", "idiom-restart-callee");
    let callee = executor
        .start_agent(&component.id, callee_key.clone())
        .await?;
    let caller_key = agent_key!("CancelTester", "idiom-restart-caller");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let promise = create_promise(&executor, &component, &callee_key).await?;
    let drop_after = create_promise(&executor, &component, &caller_key).await?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &caller_key,
            &key,
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                "idiom-restart-callee".to_value(),
                promise,
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    let caller_invocation = executor
        .external_invocation_key(
            &caller.agent_id,
            &key,
            "drop_cooperative_call_when_released",
        )
        .await?;
    let callee_invocation = wait_for_started_call(&executor, &callee).await?;
    let mut settlement = executor
        .gate_before_next_append(&caller.agent_id, |entry| {
            matches!(entry, OplogEntry::AgentInvocationSettled { .. })
        })
        .await;
    executor
        .complete_promise(&caller.environment_id, &promise_id(&drop_after), vec![1])
        .await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, settlement.entered()).await?;
    wait_for_cancelled_call(&executor, &caller).await?;
    assert!(
        !executor
            .stored_oplog(&caller.agent_id)
            .await
            .iter()
            .any(|entry| is_settlement_of(entry, &caller_invocation))
    );
    settlement.abort();
    let dropped = DroppedCooperativeCall {
        caller_key,
        caller,
        caller_invocation,
        callee_key,
        callee,
        callee_invocation,
    };
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        0,
        "the held cancel never reached the target"
    );

    let fingerprint = executor.agent_fingerprint(&dropped.caller.agent_id).await?;
    executor.release().await?;
    remove_cached_status_and_result_index(deps, &context, &dropped.caller, fingerprint).await?;
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while held.count() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        0
    );
    executor.release().await?;
    remove_cached_status_and_result_index(deps, &context, &dropped.caller, fingerprint).await?;
    let executor = start(deps, &context).await?;
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    assert!(!executor.worker_is_loaded(&dropped.caller).await);
    assert_eq!(executor.instance_load_count(&dropped.caller.agent_id), 0);
    assert!(
        executor
            .attached_agent_status(&dropped.caller.agent_id)
            .await?
            .awaited_rpc
            .pending_cancellations
            .is_empty()
    );

    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    assert_eq!(
        get_value(&executor, &component, &dropped.callee_key).await?,
        4,
        "the callee stopped before its second addition"
    );
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        1
    );
    OplogShape::of(
        &executor
            .get_oplog(&dropped.caller, OplogIndex::INITIAL)
            .await?,
    )
    .assert_settled();
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn archived_external_drop_recovery_crosses_tonic_without_adopting_fork_authority(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor_test_utils::{agent_oplog_length, archived_oplog_chunks};
    use std::sync::atomic::Ordering;

    let context = TestContext::new(last_unique_id);
    let configure = Arc::new(
        |config: &mut golem_worker_executor::services::golem_config::GolemConfig| {
            config.oplog.max_payload_size = 0;
            config.oplog.indexed_storage_layers = 2;
            config.oplog.blob_storage_layers = 0;
            config.oplog.entry_count_limit = 32;
        },
    );
    let held = HeldCancels::default();
    let crate::fork::RemoteStreamingRpc { executor, .. } =
        crate::fork::start_with_remote_streaming_rpc_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                configure: Some(configure.clone()),
                ..holding_cancels(&held)
            },
        )
        .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let dropped = drop_cooperative_call(&executor, &component, "archived-wire", &held).await?;
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    let source = executor.stored_oplog(&dropped.caller.agent_id).await;
    let cancelled = source
        .iter()
        .position(|entry| matches!(entry, OplogEntry::Cancelled { .. }))
        .map(|offset| OplogIndex::from_u64(offset as u64 + 1))
        .unwrap();
    assert!(
        source.iter().any(|entry| matches!(
            entry,
            OplogEntry::AwaitedRpc {
                record: OplogPayload::External { .. },
                ..
            }
        )),
        "the binding must require external payload hydration"
    );
    let incomplete = source.iter().position(|entry| matches!(entry, OplogEntry::Start {
        function_name: golem_common::model::oplog::host_functions::HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult, ..
    })).map(|offset| OplogIndex::from_u64(offset as u64 + 1)).unwrap();
    let rejected_child = crate::fork::fresh_fork_target(&dropped.caller);
    assert!(
        crate::fork::fork_worker_to(&executor, &dropped.caller, &rejected_child, incomplete)
            .await
            .unwrap_err()
            .to_string()
            .contains("incomplete")
    );

    let fork = crate::fork::fresh_fork_target(&dropped.caller);
    let cut = OplogIndex::from_u64(source.len() as u64);
    crate::fork::fork_worker_to(&executor, &dropped.caller, &fork, cut).await?;
    let copied = executor.stored_oplog(&fork.agent_id).await;
    assert!(copied.iter().any(|entry| matches!(
        entry,
        OplogEntry::Cancelled {
            awaited_rpc_binding: None,
            ..
        }
    )));
    let mut forked_facts = 0;
    for entry in &copied {
        if let OplogEntry::AwaitedRpc { record, .. } = entry {
            assert!(matches!(
                executor
                    .stored_payload(&fork.agent_id, record.clone())
                    .await?,
                AwaitedRpcRecord::Forked { .. }
            ));
            forked_facts += 1;
        }
    }
    assert!(forked_facts > 0);
    crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &fork,
        None,
        "create_promise",
        data_value!(),
    )
    .await?;
    let fork_status = executor.attached_agent_status(&fork.agent_id).await?;
    assert!(fork_status.awaited_rpc.bindings.is_empty());
    assert!(fork_status.awaited_rpc.pending_cancellations.is_empty());
    assert!(fork_status.awaited_rpc.reservations.is_empty());
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        0
    );

    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            create_promise(&executor, &component, &dropped.caller_key).await?;
            let archived = archived_oplog_chunks(deps, &context, &dropped.caller, 1)
                .await?
                .iter()
                .map(|(last, _)| *last)
                .max()
                .unwrap_or(0);
            let last = executor.get_oplog_last_index(&dropped.caller).await?;
            let primary = agent_oplog_length(deps, &context, &dropped.caller).await?;
            if archived >= cancelled.as_u64() && primary == last - archived {
                break;
            }
        }
        anyhow::Ok(())
    })
    .await??;
    let fingerprint = executor.agent_fingerprint(&dropped.caller.agent_id).await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    executor.release().await?;
    remove_cached_status_and_result_index(deps, &context, &dropped.caller, fingerprint).await?;
    let crate::fork::RemoteStreamingRpc {
        executor,
        evidence: wire,
    } = crate::fork::start_with_remote_streaming_rpc_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(configure),
            ..Default::default()
        },
    )
    .await?;
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    assert!(
        wire.cancellation_replies.load(Ordering::SeqCst) > 0,
        "the definitive cancellation reply must cross the tonic transport"
    );
    assert_eq!(executor.instance_load_count(&dropped.caller.agent_id), 0);
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        get_value(&executor, &component, &dropped.callee_key).await?,
        4
    );
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        1
    );
    assert_eq!(cancel_ack_count(&executor, &dropped.caller).await?, 1);
    let target = executor.stored_oplog(&dropped.callee.agent_id).await;
    assert!(target.iter().any(|entry| matches!(
        entry,
        OplogEntry::AwaitedRpc {
            record: OplogPayload::External { .. },
            ..
        }
    )));
    let reservation = target
        .iter()
        .position(|entry| matches!(entry, OplogEntry::AwaitedRpc { .. }))
        .map(|offset| OplogIndex::from_u64(offset as u64 + 1))
        .unwrap();
    executor
        .revert(
            &dropped.callee,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: reservation.previous(),
            }),
        )
        .await?;
    let reverted = executor
        .attached_agent_status(&dropped.callee.agent_id)
        .await?;
    assert_eq!(
        reverted
            .awaited_rpc
            .reservations
            .get(&dropped.callee_invocation)
            .and_then(|reservation| reservation.disposition),
        Some(golem_common::model::oplog::DroppedRpcCancelDisposition::Requested),
        "the answer to the dropped call outlives the revert that removed its reservation"
    );
    assert_eq!(
        get_value(&executor, &component, &dropped.callee_key).await?,
        0,
        "the revert removed the effect of the dropped call"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reverting_only_the_source_ack_rediscovers_the_same_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let dropped = drop_cooperative_call(&executor, &component, "revert-ack", &held).await?;
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    held.release();
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    let before = executor
        .attached_agent_status(&dropped.caller.agent_id)
        .await?;
    let old_ack = before.oplog_idx;
    let OplogEntry::AwaitedRpc { record, .. } = executor
        .stored_oplog(&dropped.caller.agent_id)
        .await
        .pop()
        .unwrap()
    else {
        panic!("the acknowledgement must be the source tail");
    };
    let acknowledged = executor
        .stored_payload(&dropped.caller.agent_id, record)
        .await?;
    assert!(matches!(
        acknowledged,
        AwaitedRpcRecord::Acknowledged { .. }
    ));
    executor
        .revert(
            &dropped.caller,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: old_ack.previous(),
            }),
        )
        .await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while cancel_acks(&executor, &dropped.caller).await.unwrap().len() != 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let after = executor
        .attached_agent_status(&dropped.caller.agent_id)
        .await?;
    assert!(after.awaited_rpc.pending_cancellations.is_empty());
    assert!(after.awaited_rpc.bindings.is_empty());
    assert!(after.oplog_idx > old_ack);
    assert_eq!(
        cancel_acks(&executor, &dropped.caller).await?,
        vec![acknowledged.clone(), acknowledged],
        "the repeated acknowledgement records the same cancellation, binding and outcome"
    );
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        1
    );
    assert_eq!(
        get_value(&executor, &component, &dropped.callee_key).await?,
        4
    );
    assert!(!executor.worker_is_loaded(&dropped.caller).await);
    executor.release().await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_durable_fence_refuses_the_original_dispatch_released_after_source_ack(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::PublicAgentInvocation;

    for wire in [false, true] {
        let context = TestContext::new(last_unique_id);
        let held = HeldCancels::default();
        let executor = if wire {
            crate::fork::start_with_remote_streaming_rpc_overrides(
                deps,
                &context,
                holding_cancels(&held),
            )
            .await?
            .executor
        } else {
            start_with_overrides(deps, &context, holding_cancels(&held)).await?
        };
        let component = executor
            .component_dep(&context.default_environment_id, agent_rpc_rust)
            .store()
            .await?;
        let callee_name = "fence-first-callee";
        let callee_key = agent_key!("RpcBlockingCounter", callee_name);
        let callee = executor
            .start_agent(&component.id, callee_key.clone())
            .await?;
        let caller_key = agent_key!("CancelTester", "fence-first-caller");
        let caller = executor
            .start_agent(&component.id, caller_key.clone())
            .await?;
        let promise = create_promise(&executor, &component, &callee_key).await?;
        let drop_after = create_promise(&executor, &component, &caller_key).await?;
        held.delay_next_dispatch();
        let key = IdempotencyKey::fresh();
        executor
            .invoke_agent_with_key(
                &component,
                &caller_key,
                &key,
                "drop_cooperative_call_when_released",
                crate::raw_params(vec![
                    callee_name.to_value(),
                    promise,
                    4u64.to_value(),
                    drop_after.clone(),
                ]),
            )
            .await?;
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            while !held.has_delayed_dispatch() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        executor
            .complete_promise(&caller.environment_id, &promise_id(&drop_after), vec![1])
            .await?;
        let caller_invocation = executor
            .external_invocation_key(
                &caller.agent_id,
                &key,
                "drop_cooperative_call_when_released",
            )
            .await?;
        wait_for_settled(&executor, &caller, &caller_invocation).await?;
        held.release();
        wait_for_cancel_ack(&executor, &caller).await?;
        let state = executor.attached_agent_status(&callee.agent_id).await?;
        assert!(
            state
                .awaited_rpc
                .reservations
                .values()
                .any(|target| target.disposition
                    == Some(golem_common::model::oplog::DroppedRpcCancelDisposition::Fenced))
        );
        let invocation = *state.awaited_rpc.reservations.keys().next().unwrap();
        assert!(!state.invocation_results.contains_key(&invocation));
        assert!(state.pending_invocations.is_empty());
        assert!(
            matches!(
                held.release_dispatch().await,
                Err(golem_worker_executor::services::rpc::RpcError::Cancelled { .. })
            ),
            "the source must learn that its call was cancelled"
        );
        let state = executor.attached_agent_status(&callee.agent_id).await?;
        assert!(!state.invocation_results.contains_key(&invocation));
        assert!(state.pending_invocations.is_empty());
        assert_eq!(get_value(&executor, &component, &callee_key).await?, 0);
        let oplog = executor.get_oplog(&callee, OplogIndex::INITIAL).await?;
        assert!(!oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "add_unless_cancelled")
        )));
        assert_eq!(cancel_ack_count(&executor, &caller).await?, 1);
        executor.release().await?;
    }
    Ok(())
}

/// A dispatch that was sent before the drop can arrive after the source acknowledged the target's
/// fence and the target was reverted to before it, twice.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reverting_a_target_past_its_fence_still_refuses_the_delayed_dispatch(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::DroppedRpcCancelDisposition;

    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let callee_name = "revert-fence-callee";
    let callee_key = agent_key!("RpcBlockingCounter", callee_name);
    let callee = executor
        .start_agent(&component.id, callee_key.clone())
        .await?;
    let caller_key = agent_key!("CancelTester", "revert-fence-caller");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let promise = create_promise(&executor, &component, &callee_key).await?;
    let drop_after = create_promise(&executor, &component, &caller_key).await?;
    let before_reservation = executor.get_oplog_last_index(&callee).await?;
    held.delay_next_dispatch();
    executor
        .invoke_agent(
            &component,
            &caller_key,
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                callee_name.to_value(),
                promise,
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while !held.has_delayed_dispatch() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    executor
        .complete_promise(&caller.environment_id, &promise_id(&drop_after), vec![1])
        .await?;
    held.release();
    wait_for_cancel_ack(&executor, &caller).await?;

    for _ in 0..2 {
        executor
            .revert(
                &callee,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: OplogIndex::from_u64(before_reservation),
                }),
            )
            .await?;
        let dispositions = executor
            .attached_agent_status(&callee.agent_id)
            .await?
            .awaited_rpc
            .reservations
            .values()
            .map(|reservation| reservation.disposition)
            .collect::<Vec<_>>();
        assert_eq!(dispositions, [Some(DroppedRpcCancelDisposition::Fenced)]);
    }

    held.release_dispatch()
        .await
        .expect_err("the fence must refuse the dispatch after the reverts");
    assert!(
        started_invocation(&executor, &callee, "add_unless_cancelled")
            .await?
            .is_none(),
        "the dropped call must never start"
    );
    assert_eq!(get_value(&executor, &component, &callee_key).await?, 0);
    executor.release().await?;
    Ok(())
}

/// The cut keeps the started invocation of the dropped call and removes its cancel request. The
/// invocation runs again and would wait for its promise forever without a new request.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reverting_a_target_past_the_cancel_request_cancels_the_resumed_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let dropped = drop_cooperative_call(&executor, &component, "revert-request", &held).await?;
    held.release();
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    let request = executor
        .stored_oplog(&dropped.callee.agent_id)
        .await
        .iter()
        .position(|entry| matches!(entry, OplogEntry::InvocationCancelRequested { .. }))
        .map(|offset| OplogIndex::from_u64(offset as u64 + 1))
        .expect("the target must record the cancel request");

    executor
        .revert(
            &dropped.callee,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: request.previous(),
            }),
        )
        .await?;

    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        2,
        "the revert removed the first request and recorded one of its own"
    );
    assert_eq!(cancel_ack_count(&executor, &dropped.caller).await?, 1);
    assert_eq!(
        get_value(&executor, &component, &dropped.callee_key).await?,
        4,
        "the resumed invocation stopped before its second effect"
    );
    executor.release().await?;
    Ok(())
}

/// The cut is at the `Suspend` entry of the target, so the folded status after the revert is
/// suspended, and only the repeated cancel request gives the target a reason to start. The target
/// waits for its cancel signal too, which must not keep it from suspending.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reverting_a_target_to_its_suspension_starts_it_for_the_repeated_cancel(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..holding_cancels(&held)
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let running = start_cooperative_call(&executor, &component, "revert-suspend").await?;
    executor
        .wait_for_status(
            &running.call.callee,
            AgentStatus::Suspended,
            OUTCOME_TIMEOUT,
        )
        .await?;
    let suspended_at = executor
        .stored_oplog(&running.call.callee.agent_id)
        .await
        .iter()
        .rposition(|entry| matches!(entry, OplogEntry::Suspend { .. }))
        .map(|offset| OplogIndex::from_u64(offset as u64 + 1))
        .expect("the suspended target must record its suspension");
    let dropped = running.drop_call(&executor, &held).await?;
    held.release();
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );

    revert_to(&executor, &dropped.callee, suspended_at).await?;

    // Reading the oplog does not start the agent, so only the revert can run the invocation.
    wait_for_entry_after_revert(&executor, &dropped.callee, |entry| {
        matches!(entry, OplogEntry::AgentInvocationFinished { invocation_id, .. }
            | OplogEntry::AgentInvocationFailed { invocation_id, .. }
            if *invocation_id == dropped.callee_invocation)
    })
    .await?;
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    executor.release().await?;
    Ok(())
}

/// The callee finished before the cancel of the dropped call arrived. The cut makes its invocation
/// run again, which nobody waits for, so the revert must cancel it.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reverting_a_target_cancels_a_dropped_call_that_had_finished(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let running = start_cooperative_call(&executor, &component, "revert-finished").await?;
    let promise = promise_id(&running.promise);
    let dropped = running.drop_call(&executor, &held).await?;
    executor
        .complete_promise(&dropped.callee.environment_id, &promise, vec![1])
        .await?;
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Completed
    );
    held.release();
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        0,
        "a finished invocation gets no cancel request"
    );
    let started = executor
        .stored_oplog(&dropped.callee.agent_id)
        .await
        .iter()
        .position(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id, .. } if *invocation_id == dropped.callee_invocation))
        .map(|offset| OplogIndex::from_u64(offset as u64 + 1))
        .expect("the callee started the call");

    revert_to(&executor, &dropped.callee, started).await?;

    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        1,
        "the revert must request the cancellation of the invocation that runs again"
    );
    executor.release().await?;
    Ok(())
}

/// The cut removes the reservation of an undropped call, but its invocation stays queued. A drop
/// after the revert must still withdraw it.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reverting_a_target_keeps_a_queued_awaited_call_cancellable(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    held.release();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let queued = queue_cooperative_call(&executor, &component, "revert-queued-drop").await?;

    revert_to(&executor, &queued.callee, queued.before_reservation).await?;
    executor
        .complete_promise(
            &queued.caller.environment_id,
            &promise_id(&queued.drop_after),
            vec![1],
        )
        .await?;
    wait_for_cancel_ack(&executor, &queued.caller).await?;

    executor
        .complete_promise(
            &queued.callee.environment_id,
            &promise_id(&queued.blocker),
            vec![1],
        )
        .await?;
    assert_eq!(
        get_value(&executor, &component, &queued.callee_key).await?,
        0,
        "the withdrawn call must not run after the call that blocked it"
    );
    assert!(
        started_invocation(&executor, &queued.callee, "add_unless_cancelled")
            .await?
            .is_none()
    );
    executor.release().await?;
    Ok(())
}

/// A caller that restarts after the target's revert reserves the same call again. The target
/// must accept it for the invocation that it still has in its queue, and run that one once.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reverting_a_target_keeps_a_queued_awaited_call_open_to_its_caller(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    held.release();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let queued = queue_cooperative_call(&executor, &component, "revert-queued-repeat").await?;

    revert_to(&executor, &queued.callee, queued.before_reservation).await?;
    let accepted_before = held.accepted_reservations();
    executor.simulated_crash(&queued.caller).await?;
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while held.accepted_reservations() == accepted_before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the target refused the repeated reservation"))?;

    executor
        .complete_promise(
            &queued.callee.environment_id,
            &promise_id(&queued.blocker),
            vec![1],
        )
        .await?;
    let started = wait_for_started_call(&executor, &queued.callee).await?;
    executor
        .complete_promise(
            &queued.caller.environment_id,
            &promise_id(&queued.drop_after),
            vec![1],
        )
        .await?;
    wait_for_cancel_ack(&executor, &queued.caller).await?;
    assert_eq!(
        wait_for_outcome(&executor, &queued.callee, started).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        wait_for_outcome(&executor, &queued.caller, queued.caller_invocation).await?,
        InvocationLifecycleState::Completed
    );
    assert_eq!(
        get_value(&executor, &component, &queued.callee_key).await?,
        4,
        "the queued call ran once and stopped before its second effect"
    );
    executor.release().await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn dropped_rpc_cancel_and_lost_reply_cross_independent_executor_owners(
    _tracing: &Tracing,
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::{ShardEpoch, ShardId};
    use golem_worker_executor::services::shard::ShardService;
    use golem_worker_executor_test_utils::{EmulatedWorkerService, WorkerServiceOptions};
    use std::collections::HashMap;
    use std::sync::OnceLock;

    let context = TestContext::new(last_unique_id);
    // The source executor reaches the target executor only through the worker service.
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().component_owner(context.account_id),
    )
    .await?;
    let target_shard = Arc::new(OnceLock::<Arc<dyn ShardService>>::new());
    let target = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_shard_service: Some(Arc::new({
                let shard = target_shard.clone();
                move |inner| {
                    let _ = shard.set(inner.clone());
                    inner
                }
            })),
            ..Default::default()
        }
        .with_worker_service(&worker_service),
    )
    .await?;
    let component = target
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let number_of_shards = 2;
    let mut attempt = 0;
    let (callee_name, callee_key, callee) = loop {
        let name = format!("two-owner-callee-{attempt}");
        let key = agent_key!("RpcBlockingCounter", name.clone());
        let agent = target.start_agent(&component.id, key.clone()).await?;
        if ShardId::from_agent_id(&agent.agent_id, number_of_shards) == ShardId::new(1) {
            break (name, key, agent);
        }
        attempt += 1;
    };
    let promise = create_promise(&target, &component, &callee_key).await?;
    let source_shard = Arc::new(OnceLock::<Arc<dyn ShardService>>::new());
    let held = HeldCancels::default();
    let source = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_shard_service: Some(Arc::new({
                let shard = source_shard.clone();
                move |inner| {
                    let _ = shard.set(inner.clone());
                    inner
                }
            })),
            wrap_rpc: Some(Arc::new({
                let shard = source_shard.clone();
                let held = held.clone();
                let worker_service = worker_service.clone();
                move |_| {
                    held.wrap(Arc::new(worker_service.remote_rpc(
                        shard.get().unwrap().clone(),
                        Arc::new(DisabledEnvironmentStateService),
                    )))
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let mut attempt = 0;
    let (caller_key, caller) = loop {
        let key = agent_key!("CancelTester", format!("two-owner-caller-{attempt}"));
        let agent = source.start_agent(&component.id, key.clone()).await?;
        if ShardId::from_agent_id(&agent.agent_id, number_of_shards) == ShardId::new(0) {
            break (key, agent);
        }
        attempt += 1;
    };
    let drop_after = create_promise(&source, &component, &caller_key).await?;
    let caller_shard = ShardId::from_agent_id(&caller.agent_id, number_of_shards);
    let callee_shard = ShardId::from_agent_id(&callee.agent_id, number_of_shards);
    source_shard.get().unwrap().install_unexpiring(
        number_of_shards,
        &HashMap::from([(caller_shard, ShardEpoch(0))]),
    );
    target_shard.get().unwrap().install_unexpiring(
        number_of_shards,
        &HashMap::from([(callee_shard, ShardEpoch(0))]),
    );
    assert!(
        source_shard
            .get()
            .unwrap()
            .check_admission(&callee.agent_id)
            .is_err()
    );
    assert!(
        target_shard
            .get()
            .unwrap()
            .check_admission(&caller.agent_id)
            .is_err()
    );
    let key = IdempotencyKey::fresh();
    source
        .invoke_agent_with_key(
            &component,
            &caller_key,
            &key,
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                callee_name.to_value(),
                promise,
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    let caller_invocation = source
        .external_invocation_key(
            &caller.agent_id,
            &key,
            "drop_cooperative_call_when_released",
        )
        .await?;
    let callee_invocation = wait_for_started_call(&target, &callee).await?;
    source
        .complete_promise(&caller.environment_id, &promise_id(&drop_after), vec![1])
        .await?;
    wait_for_settled(&source, &caller, &caller_invocation).await?;
    assert_eq!(
        cancel_requests(&target, &callee, &callee_invocation).await,
        0
    );
    held.lose_next_reply();
    held.release();
    wait_for_cancel_ack(&source, &caller).await?;
    assert!(
        held.count() >= 2,
        "a lost wire reply requires a second attempt"
    );
    assert_eq!(
        wait_for_outcome(&target, &callee, callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(get_value(&target, &component, &callee_key).await?, 4);
    assert_eq!(
        cancel_requests(&target, &callee, &callee_invocation).await,
        1
    );
    assert_eq!(cancel_ack_count(&source, &caller).await?, 1);
    assert_eq!(source.instance_load_count(&callee.agent_id), 0);
    assert_eq!(target.instance_load_count(&caller.agent_id), 0);
    source.release().await?;
    target.release().await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn interrupting_a_source_does_not_strand_its_committed_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let dropped = drop_cooperative_call(&executor, &component, "idiom-interrupt", &held).await?;
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    let blocker = agent_key!("RpcBlockingCounter", "idiom-interrupt-blocker");
    executor.start_agent(&component.id, blocker.clone()).await?;
    let promise = create_promise(&executor, &component, &blocker).await?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &dropped.caller_key,
            &key,
            "await_counter",
            crate::raw_params(vec!["idiom-interrupt-blocker".to_value(), promise]),
        )
        .await?;
    let blocked = executor
        .external_invocation_key(&dropped.caller.agent_id, &key, "await_counter")
        .await?;
    wait_until_started(&executor, &dropped.caller, &blocked).await?;
    let loads = executor.instance_load_count(&dropped.caller.agent_id);
    executor.interrupt(&dropped.caller).await?;
    assert!(!executor.worker_is_loaded(&dropped.caller).await);
    held.release();
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        1
    );
    assert!(!executor.worker_is_loaded(&dropped.caller).await);
    assert_eq!(
        executor.instance_load_count(&dropped.caller.agent_id),
        loads
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_lost_target_reply_retries_without_duplicate_requests_or_execution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let dropped = drop_cooperative_call(&executor, &component, "idiom-lost-reply", &held).await?;
    wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
    held.lose_next_reply();
    held.release();
    wait_for_cancel_ack(&executor, &dropped.caller).await?;
    assert!(held.count() >= 2);
    assert_eq!(
        wait_for_outcome(&executor, &dropped.callee, dropped.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(
        cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
        1
    );
    assert_eq!(
        executor
            .stored_oplog(&dropped.callee.agent_id)
            .await
            .iter()
            .filter(
                |entry| matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id, .. }
            if invocation_id == &dropped.callee_invocation)
            )
            .count(),
        1
    );
    assert_eq!(cancel_ack_count(&executor, &dropped.caller).await?, 1);
    assert_eq!(
        get_value(&executor, &component, &dropped.callee_key).await?,
        4
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn stalled_source_acknowledgements_do_not_starve_a_new_source_or_queue_repeated_jobs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let held = HeldCancels::default();
    let executor = start_with_overrides(deps, &context, holding_cancels(&held)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let mut stalled = Vec::new();
    for n in 0..4 {
        let dropped =
            drop_cooperative_call(&executor, &component, &format!("idiom-stalled-{n}"), &held)
                .await?;
        wait_for_settled(&executor, &dropped.caller, &dropped.caller_invocation).await?;
        let gate = executor
            .gate_after_next_append(&dropped.caller.agent_id, |entry| {
                let OplogEntry::AwaitedRpc { record, .. } = entry else {
                    return false;
                };
                let record = match record {
                    OplogPayload::Inline(record) => record.as_ref(),
                    OplogPayload::SerializedInline {
                        cached: Some(record),
                        ..
                    }
                    | OplogPayload::External {
                        cached: Some(record),
                        ..
                    } => record.as_ref(),
                    _ => return false,
                };
                matches!(record, AwaitedRpcRecord::Acknowledged { .. })
            })
            .await;
        let activity = crate::invocation_waits::cancellation_recovery(&dropped.caller.agent_id);
        stalled.push((dropped, gate, activity));
    }
    held.release();
    for (_, gate, _) in &mut stalled {
        tokio::time::timeout(OUTCOME_TIMEOUT, gate.entered()).await?;
    }
    let baseline: Vec<_> = stalled
        .iter()
        .map(|(_, _, activity)| activity.counts())
        .collect();
    assert!(baseline.iter().all(|counts| counts[1] == 1));
    let sent = held.count();

    // The acknowledgements remain held beyond the I/O attempt budget and several rescans.
    // Timing out their receipts and submitting replacement actor jobs is not safe recovery.
    tokio::time::sleep(Duration::from_secs(12)).await;
    let healthy = drop_cooperative_call(&executor, &component, "idiom-healthy", &held).await?;
    wait_for_cancel_ack(&executor, &healthy.caller).await?;
    assert_eq!(
        wait_for_outcome(&executor, &healthy.callee, healthy.callee_invocation).await?,
        InvocationLifecycleState::Cancelled
    );
    assert_eq!(held.count(), sent + 1);
    for ((_, _, activity), expected) in stalled.iter().zip(&baseline) {
        assert_eq!(
            activity.counts(),
            *expected,
            "a pending actor receipt was resubmitted"
        );
    }
    for (dropped, gate, _) in stalled {
        gate.release();
        assert!(
            executor
                .attached_agent_status(&dropped.caller.agent_id)
                .await?
                .awaited_rpc
                .pending_cancellations
                .is_empty()
        );
        assert_eq!(cancel_ack_count(&executor, &dropped.caller).await?, 1);
        assert_eq!(
            cancel_requests(&executor, &dropped.callee, &dropped.callee_invocation).await,
            1
        );
    }
    Ok(())
}

async fn wait_for_cancel_ack(
    executor: &TestWorkerExecutor,
    source: &OwnedAgentId,
) -> anyhow::Result<()> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while cancel_ack_count(executor, source).await? == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await?
}

async fn cancel_ack_count(
    executor: &TestWorkerExecutor,
    source: &OwnedAgentId,
) -> anyhow::Result<usize> {
    Ok(cancel_acks(executor, source).await?.len())
}

/// Every acknowledgement the source recorded, reverted ones included.
async fn cancel_acks(
    executor: &TestWorkerExecutor,
    source: &OwnedAgentId,
) -> anyhow::Result<Vec<AwaitedRpcRecord>> {
    let mut acks = Vec::new();
    for entry in executor.stored_oplog(&source.agent_id).await {
        if let OplogEntry::AwaitedRpc { record, .. } = entry {
            let record = executor.stored_payload(&source.agent_id, record).await?;
            if matches!(record, AwaitedRpcRecord::Acknowledged { .. }) {
                acks.push(record);
            }
        }
    }
    Ok(acks)
}

fn holding_cancels(held: &HeldCancels) -> TestExecutorOverrides {
    let held = held.clone();
    TestExecutorOverrides {
        wrap_rpc: Some(Arc::new(move |rpc| held.wrap(rpc))),
        ..Default::default()
    }
}

/// A caller that dropped its awaited `add_unless_cancelled(promise, 4)` call to a counter whose
/// invocation runs, and whose cancel the held RPC holds.
struct DroppedCooperativeCall {
    caller_key: ParsedAgentKey,
    caller: OwnedAgentId,
    caller_invocation: InvocationId,
    callee_key: ParsedAgentKey,
    callee: OwnedAgentId,
    callee_invocation: InvocationId,
}

/// The same call while the caller still awaits it.
struct RunningCooperativeCall {
    call: DroppedCooperativeCall,
    /// The promise that the callee waits for.
    promise: SchemaValue,
    drop_after: SchemaValue,
}

impl RunningCooperativeCall {
    /// Makes the caller drop the call, and waits until `held` holds its cancel.
    async fn drop_call(
        self,
        executor: &TestWorkerExecutor,
        held: &HeldCancels,
    ) -> anyhow::Result<DroppedCooperativeCall> {
        executor
            .complete_promise(
                &self.call.caller.environment_id,
                &promise_id(&self.drop_after),
                vec![1],
            )
            .await?;
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            while held.count() == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| anyhow!("the caller sent no cancel for the dropped call"))?;
        Ok(self.call)
    }
}

/// An undropped `add_unless_cancelled` call that waits in the queue of a counter, behind an
/// `await_promise(blocker)` invocation that runs.
struct QueuedCooperativeCall {
    caller: OwnedAgentId,
    caller_invocation: InvocationId,
    callee_key: ParsedAgentKey,
    callee: OwnedAgentId,
    blocker: SchemaValue,
    drop_after: SchemaValue,
    /// The start of the blocking invocation, before the target reserved the call.
    before_reservation: OplogIndex,
}

async fn queue_cooperative_call(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &str,
) -> anyhow::Result<QueuedCooperativeCall> {
    let callee_name = format!("{name}-callee");
    let callee_key = agent_key!("RpcBlockingCounter", callee_name.clone());
    let callee = executor
        .start_agent(&component.id, callee_key.clone())
        .await?;
    let caller_key = agent_key!("CancelTester", format!("{name}-caller"));
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let blocker = create_promise(executor, component, &callee_key).await?;
    let promise = create_promise(executor, component, &callee_key).await?;
    let drop_after = create_promise(executor, component, &caller_key).await?;

    let blocking = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            component,
            &callee_key,
            &blocking,
            "await_promise",
            crate::raw_params(vec![blocker.clone()]),
        )
        .await?;
    let blocking = executor
        .external_invocation_key(&callee.agent_id, &blocking, "await_promise")
        .await?;
    wait_until_started(executor, &callee, &blocking).await?;
    let before_reservation = executor
        .stored_oplog(&callee.agent_id)
        .await
        .iter()
        .position(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id, .. } if *invocation_id == blocking))
        .map(|offset| OplogIndex::from_u64(offset as u64 + 1))
        .expect("the blocking invocation started");

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            component,
            &caller_key,
            &key,
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                callee_name.to_value(),
                promise,
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    let caller_invocation = executor
        .external_invocation_key(
            &caller.agent_id,
            &key,
            "drop_cooperative_call_when_released",
        )
        .await?;
    executor
        .wait_for_oplog(
            &callee,
            OUTCOME_TIMEOUT,
            "the awaited call to be queued",
            |oplog| {
                oplog.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::PendingAgentInvocation(pending)
                        if matches!(&pending.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.method_name == "add_unless_cancelled"))
                })
            },
        )
        .await?;
    Ok(QueuedCooperativeCall {
        caller,
        caller_invocation,
        callee_key,
        callee,
        blocker,
        drop_after,
        before_reservation,
    })
}

async fn revert_to(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    last_oplog_index: OplogIndex,
) -> anyhow::Result<()> {
    executor
        .revert(
            agent,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex { last_oplog_index }),
        )
        .await
}

/// Waits until an entry that follows the last `Revert` of the agent satisfies `predicate`.
async fn wait_for_entry_after_revert(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    predicate: impl Fn(&OplogEntry) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while !executor
            .stored_oplog(&agent.agent_id)
            .await
            .iter()
            .rev()
            .take_while(|entry| !matches!(entry, OplogEntry::Revert { .. }))
            .any(&predicate)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the entry was not recorded after the revert"))
}

async fn drop_cooperative_call(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &str,
    held: &HeldCancels,
) -> anyhow::Result<DroppedCooperativeCall> {
    start_cooperative_call(executor, component, name)
        .await?
        .drop_call(executor, held)
        .await
}

async fn start_cooperative_call(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &str,
) -> anyhow::Result<RunningCooperativeCall> {
    let callee_name = format!("{name}-callee");
    let callee_key = agent_key!("RpcBlockingCounter", callee_name.clone());
    let callee = executor
        .start_agent(&component.id, callee_key.clone())
        .await?;
    let caller_key = agent_key!("CancelTester", format!("{name}-caller"));
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let promise = create_promise(executor, component, &callee_key).await?;
    let drop_after = create_promise(executor, component, &caller_key).await?;

    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            component,
            &caller_key,
            &key,
            "drop_cooperative_call_when_released",
            crate::raw_params(vec![
                callee_name.to_value(),
                promise.clone(),
                4u64.to_value(),
                drop_after.clone(),
            ]),
        )
        .await?;
    let caller_invocation = executor
        .external_invocation_key(
            &caller.agent_id,
            &key,
            "drop_cooperative_call_when_released",
        )
        .await?;
    let callee_invocation = wait_for_started_call(executor, &callee).await?;
    Ok(RunningCooperativeCall {
        call: DroppedCooperativeCall {
            caller_key,
            caller,
            caller_invocation,
            callee_key,
            callee,
            callee_invocation,
        },
        promise,
        drop_after,
    })
}

/// Waits until the counter started `add_unless_cancelled`, and returns that invocation.
async fn wait_for_started_call(
    executor: &TestWorkerExecutor,
    callee: &OwnedAgentId,
) -> anyhow::Result<InvocationId> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        loop {
            if let Some(id) = started_invocation(executor, callee, "add_unless_cancelled").await? {
                break anyhow::Ok(id);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the callee did not start the call"))?
}

/// Waits until the caller's oplog holds the `Cancelled` entry of a dropped call.
async fn wait_for_cancelled_call(
    executor: &TestWorkerExecutor,
    caller: &OwnedAgentId,
) -> anyhow::Result<()> {
    wait_for_entry(executor, caller, |entry| {
        matches!(entry, OplogEntry::Cancelled { .. })
    })
    .await
}

async fn wait_for_finished(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    invocation_id: &InvocationId,
) -> anyhow::Result<()> {
    wait_for_entry(executor, agent, |entry| {
        matches!(entry, OplogEntry::AgentInvocationFinished { invocation_id: finished, .. } if finished == invocation_id)
    })
    .await
}

async fn wait_for_terminal_work(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    invocation_id: &InvocationId,
) -> anyhow::Result<()> {
    wait_for_entry(executor, agent, |entry| {
        is_settlement_of(entry, invocation_id)
            || matches!(entry,
                OplogEntry::AgentInvocationFinished { invocation_id: id, awaits_settlement: false, .. }
                | OplogEntry::AgentInvocationFailed { invocation_id: id, awaits_settlement: false, .. }
                    if id == invocation_id)
    })
    .await
}

async fn wait_for_settled(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    invocation_id: &InvocationId,
) -> anyhow::Result<()> {
    wait_for_entry(executor, agent, |entry| {
        is_settlement_of(entry, invocation_id)
    })
    .await
}

fn is_settlement_of(entry: &OplogEntry, invocation_id: &InvocationId) -> bool {
    matches!(entry, OplogEntry::AgentInvocationSettled { invocation_id: settled, .. } if settled == invocation_id)
}

async fn wait_for_entry(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    matches: impl Fn(&OplogEntry) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(OUTCOME_TIMEOUT, async {
        while !executor
            .stored_oplog(&agent.agent_id)
            .await
            .iter()
            .any(&matches)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the expected oplog entry was not recorded"))
}

/// The number of recorded cancel requests of `invocation_id`.
async fn cancel_requests(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    invocation_id: &InvocationId,
) -> usize {
    executor
        .stored_oplog(&agent.agent_id)
        .await
        .iter()
        .filter(|entry| matches!(entry, OplogEntry::InvocationCancelRequested { invocation_id: requested, .. } if requested == invocation_id))
        .count()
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

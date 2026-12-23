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
use crate::hot_update::{F1Control, FlakyComponentService, Outage, TestHttpServer};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ResolveRevertLastInvocationsRequest, RevertWorkerRequest,
    resolve_revert_last_invocations_response, revert_worker_response,
};
use golem_common::model::agent::{
    ParsedAgentId, RevertLastInvocations, RevertToOplogIndex, RevertWorkerTarget,
};
use golem_common::model::component::{ComponentDto, ComponentRevision};
use golem_common::model::oplog::{OplogEntry, PublicOplogEntry};
use golem_common::model::{AgentId, AgentStatus, IdempotencyKey, OplogIndex, OwnedAgentId};
use golem_common::{agent_id, data_value};
use golem_test_framework::dsl::{AgentResult, TestDsl, update_counts};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start, start_with_overrides,
};
use log::info;
use pretty_assertions::{assert_eq, assert_ne};
use std::collections::HashMap;
use std::sync::Arc;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn self_revert_is_rejected_without_stopping_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent = agent_id!("GolemHostApi", "self-revert");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;

    for (method, target) in [
        ("revert_agent_result", 1u64),
        ("revert_last_invocations_result", 1u64),
        ("revert_last_invocations_result", u64::MAX),
    ] {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            executor.invoke_and_await_agent(
                &component,
                &agent,
                method,
                data_value!(worker.clone(), target),
            ),
        )
        .await??
        .into_typed::<Result<(), String>>()?;
        assert!(
            result.unwrap_err().contains("Self-revert is not supported"),
            "self rejection must precede count resolution"
        );
        let metadata = executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "get_self_metadata_result",
                data_value!(),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        assert_eq!(metadata, Ok(agent.to_string()));
    }

    executor.simulated_crash(&worker).await?;
    let metadata = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(metadata, Ok(agent.to_string()));
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Revert { .. }))
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn revert_successful_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id1 = agent_id!("RpcCounter", "counter1");
    let worker_id1 = executor
        .start_agent(&component.id, agent_id1.clone())
        .await?;
    executor.log_output(&worker_id1).await?;

    let agent_id2 = agent_id!("RpcCounter", "counter2");
    let worker_id2 = executor
        .start_agent(&component.id, agent_id2.clone())
        .await?;

    // counter1.inc_by(5)
    executor
        .invoke_and_await_agent(&component, &agent_id1, "inc_by", data_value!(5u64))
        .await?;

    // counter2.inc_by(1)
    executor
        .invoke_and_await_agent(&component, &agent_id2, "inc_by", data_value!(1u64))
        .await?;
    let retained_index = executor
        .get_oplog(&worker_id2, OplogIndex::INITIAL)
        .await?
        .last()
        .unwrap()
        .oplog_index;

    // counter2.inc_by(2)
    executor
        .invoke_and_await_agent(&component, &agent_id2, "inc_by", data_value!(2u64))
        .await?;

    // counter2.get_value() -> 3
    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id2, "get_value", data_value!())
        .await?;

    // Revert last 2 invocations on counter2 (undoes inc_by(2) and get_value)
    executor
        .revert(
            &worker_id2,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 2,
            }),
        )
        .await?;

    // Reverting twice to the same live tail is valid even though its successor is deleted.
    for _ in 0..2 {
        executor
            .revert(
                &worker_id2,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: retained_index,
                }),
            )
            .await?;
    }
    assert!(
        executor
            .revert(
                &worker_id2,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: retained_index.next(),
                }),
            )
            .await
            .is_err(),
        "a deleted entry cannot be the retained tail"
    );

    // counter1.get_value() -> 5 (unchanged)
    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id1, "get_value", data_value!())
        .await?;

    // counter2.get_value() -> 1 (inc_by(2) was reverted)
    let result2_after = executor
        .invoke_and_await_agent(&component, &agent_id2, "get_value", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id1).await?;
    executor.check_oplog_is_queryable(&worker_id2).await?;

    let result1_value = result1.into_typed::<u64>()?;
    let result2_value = result2.into_typed::<u64>()?;
    let result2_after_value = result2_after.into_typed::<u64>()?;

    assert_eq!(result1_value, 5);
    assert_eq!(result2_value, 3);
    assert_eq!(result2_after_value, 1);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn count_based_revert_rejects_a_stale_resolution_without_writing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_id!("RpcCounter", "stale-revert");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "inc_by", data_value!(1u64))
        .await?;

    let resolution = executor
        .client
        .clone()
        .resolve_revert_last_invocations(ResolveRevertLastInvocationsRequest {
            agent_id: Some(worker_id.clone().into()),
            number_of_invocations: 1,
            environment_id: Some(context.default_environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
        })
        .await?
        .into_inner();
    let resolved = match resolution.result {
        Some(resolve_revert_last_invocations_response::Result::Success(resolved)) => resolved,
        other => anyhow::bail!("failed to resolve count-based revert: {other:?}"),
    };

    executor
        .invoke_and_await_agent(&component, &agent_id, "get_value", data_value!())
        .await?;
    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    let response = executor
        .client
        .clone()
        .revert_worker(RevertWorkerRequest {
            agent_id: Some(worker_id.clone().into()),
            target: Some(
                RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                    number_of_invocations: 1,
                })
                .into(),
            ),
            environment_id: Some(context.default_environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            principal: None,
            resolved_revert: Some(resolved),
        })
        .await?
        .into_inner();
    match response.result {
        Some(revert_worker_response::Result::Failure(error)) => {
            assert!(
                format!("{error:?}").contains("Stale count-based revert resolution"),
                "unexpected stale revert error: {error:?}"
            );
        }
        other => anyhow::bail!("stale count-based revert unexpectedly succeeded: {other:?}"),
    }

    let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        before.last().map(|entry| entry.oplog_index),
        after.last().map(|entry| entry.oplog_index),
        "stale count-based revert wrote an oplog entry"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn revert_failed_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::data_value;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_id!("FailingCounter", "revert_failed_worker");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(5u64))
        .await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(50u64))
        .await;

    let result3 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await;

    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 1,
            }),
        )
        .await?;

    let result4 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(result2.is_err());
    assert!(result3.is_err());
    assert!(
        result4.is_ok(),
        "Expected get after revert to succeed: {:?}",
        result4
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn revert_failed_worker_to_invoke_of_failed_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::data_value;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_id!("FailingCounter", "revert_failed_worker");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(5u64))
        .await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "add", data_value!(50u64))
        .await;

    let revert_target = {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        oplog
            .iter()
            .rfind(|op| matches!(op.entry, PublicOplogEntry::AgentInvocationStarted(_)))
            .cloned()
            .unwrap()
    };

    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: revert_target.oplog_index,
            }),
        )
        .await?;

    let result3 = executor
        .invoke_and_await_agent(&component, &agent_id, "get", data_value!())
        .await;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(result2.is_err());
    {
        let err3 = format!(
            "{}",
            result3.expect_err("Expected get after revert to fail")
        );
        assert!(
            err3.contains("value is too large"),
            "Expected 'value is too large' in error: {err3}"
        );
        assert!(
            !err3.contains("Oplog"),
            "Unexpected 'Oplog' in error: {err3}"
        );
    }

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn revert_auto_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::data_value;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_id!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor.log_output(&worker_id).await?;

    // Wait for the worker to finish initialization before reading the oplog
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Idle,
            std::time::Duration::from_secs(10),
        )
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    info!(
        "Updated component to version {}",
        updated_component.revision
    );

    // Get the oplog index right after initialization (before the update)
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let after_init_index = oplog.last().unwrap().oplog_index;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    // Revert to just after initialization (not INITIAL), because agents cannot
    // be invoked if their initialization is reverted.
    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: after_init_index,
            }),
        )
        .await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;

    info!("result: {result1:?}");
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // Expectation: the worker has no history so the update succeeds and then calling f2 returns
    // the current state which is 0. After the revert to just after init, calling f2 again
    // returns a random number. The traces of the update should be gone.
    assert_eq!(result1.into_typed::<u64>()?, 0);
    assert_ne!(result2.into_typed::<u64>()?, 0);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(update_counts(&metadata), (0, 0, 0));

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn revert_across_two_successful_manual_updates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_id!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let revert_target = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last()
        .unwrap()
        .oplog_index;

    let revision_two = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, revision_two.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            revision_two.revision,
            std::time::Duration::from_secs(30),
        )
        .await?;
    let revision_two_target = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last()
        .unwrap()
        .oplog_index;

    let revision_three = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, revision_three.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            revision_three.revision,
            std::time::Duration::from_secs(30),
        )
        .await?;

    let before_revert = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let first_pending_update = before_revert
        .iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::PendingUpdate { .. })
                .then_some(entry.oplog_index)
        })
        .expect("manual update should write PendingUpdate");
    let before_failed_cut = before_revert.last().unwrap().oplog_index;
    let split_result = executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: first_pending_update,
            }),
        )
        .await;
    assert!(
        split_result
            .expect_err("cut between PendingUpdate and SuccessfulUpdate must fail")
            .to_string()
            .contains("retains a snapshot-based PendingUpdate")
    );
    assert_eq!(
        executor
            .get_oplog(&worker_id, OplogIndex::INITIAL)
            .await?
            .last()
            .unwrap()
            .oplog_index,
        before_failed_cut,
        "an invalid update-boundary cut must not append Revert"
    );

    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: revision_two_target,
            }),
        )
        .await?;

    let after_middle_revert = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(after_middle_revert.into_typed::<u32>()?, 1);
    assert_eq!(metadata.component_revision, revision_two.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));

    executor.simulated_crash(&worker_id).await?;
    let middle_after_restart = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(middle_after_restart.into_typed::<u32>()?, 1);

    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: revert_target,
            }),
        )
        .await?;

    let after_revert = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(initial.into_typed::<u32>()?, 0);
    assert_eq!(after_revert.into_typed::<u32>()?, 0);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(update_counts(&metadata), (0, 0, 0));

    executor.simulated_crash(&worker_id).await?;
    let after_restart = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(after_restart.into_typed::<u32>()?, 0);

    let later_revision = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, later_revision.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            later_revision.revision,
            std::time::Duration::from_secs(30),
        )
        .await?;
    let after_later_update = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(after_later_update.into_typed::<u32>()?, 1);

    // The last two method invocations straddle the later manual update, so resolving this count
    // produces a cut in the surviving v1 history and crosses the update.
    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 2,
            }),
        )
        .await?;
    let after_count_revert = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(after_count_revert.into_typed::<u32>()?, 0);
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(update_counts(&metadata), (0, 0, 0));
    executor.check_oplog_is_queryable(&worker_id).await?;

    Ok(())
}

/// An invocation that is still pending after a revert runs without a resume: the revert starts the
/// agent again, because only the invocation loop runs pending invocations.
#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn revert_starts_the_agent_for_an_invocation_that_stays_pending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_id!("UpdateTest");
    let worker_id =
        start_reporting_update_test(&executor, &component, &agent_id, &http_server).await?;
    let cut = executor.oplog_max_index(&worker_id).await?;
    let (f1_reached, f1, pending_key) =
        queue_f3_behind_blocked_f1(&executor, &component, &agent_id, &mut http_server).await?;

    // The revert drops f1, which started, and keeps f3, which did not.
    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
        )
        .await?;
    f1_reached.resume();
    f1.abort();

    let oplog = wait_until_invocation_finished(&executor, &worker_id, &pending_key).await?;
    let revert_position = oplog
        .iter()
        .position(|entry| matches!(entry, OplogEntry::Revert { .. }))
        .expect("the revert is in the oplog");
    let starts = invocation_starts(&oplog, &pending_key);
    assert_eq!(starts.len(), 1, "{oplog:#?}");
    assert!(starts[0] > revert_position, "{oplog:#?}");

    executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &pending_key, "f3", data_value!())
        .await?;
    assert_eq!(
        invocation_starts(&executor.stored_oplog(&worker_id).await, &pending_key).len(),
        1,
        "the result of the pending invocation is read, not computed again"
    );
    Ok(())
}

/// A revert that refuses its cut has already stopped the agent, so it starts the agent again too.
#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn refused_revert_starts_the_agent_it_stopped(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_id!("UpdateTest");
    let worker_id =
        start_reporting_update_test(&executor, &component, &agent_id, &http_server).await?;
    let (f1_reached, f1, pending_key) =
        queue_f3_behind_blocked_f1(&executor, &component, &agent_id, &mut http_server).await?;

    let refused = executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: OplogIndex::from_u64(u64::MAX / 2),
            }),
        )
        .await
        .expect_err("a cut after the end of the oplog is refused");
    assert!(
        refused
            .to_string()
            .contains("Revert must retain an earlier oplog prefix"),
        "{refused}"
    );
    f1_reached.resume();
    f1.abort();

    // The refused revert writes no `Revert`, so f1 continues and f3 runs after it.
    let oplog = wait_until_invocation_finished(&executor, &worker_id, &pending_key).await?;
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Revert { .. })),
        "{oplog:#?}"
    );
    let starts = invocation_starts(&oplog, &pending_key);
    assert_eq!(starts.len(), 1, "{oplog:#?}");
    let f1_start = oplog[..starts[0]]
        .iter()
        .rposition(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
        .expect("f1 started before f3");
    assert_eq!(
        oplog[f1_start..starts[0]]
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
            .count(),
        1,
        "f1 finishes before f3 starts: {oplog:#?}"
    );
    Ok(())
}

/// A revert does not resume an agent that stays interrupted: the queued invocation waits for an
/// explicit resume, as it did before the revert.
#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn revert_keeps_an_interrupted_agent_interrupted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_id!("UpdateTest");
    let worker_id =
        start_reporting_update_test(&executor, &component, &agent_id, &http_server).await?;
    let (f1_reached, f1, pending_key) =
        queue_f3_behind_blocked_f1(&executor, &component, &agent_id, &mut http_server).await?;
    executor.interrupt(&worker_id).await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            std::time::Duration::from_secs(30),
        )
        .await?;
    f1_reached.resume();
    f1.abort();

    // A queued update without a wakeup puts an entry after `Interrupted`, so the revert can keep
    // `Interrupted` and drop the update.
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, true)
        .await?;
    let oplog = executor.stored_oplog(&worker_id).await;
    let interrupted = oplog
        .iter()
        .rposition(|entry| matches!(entry, OplogEntry::Interrupted { .. }))
        .expect("the interrupt is in the oplog");
    assert!(
        oplog[interrupted..]
            .iter()
            .any(|entry| matches!(entry, OplogEntry::PendingUpdate { .. })),
        "{oplog:#?}"
    );

    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: OplogIndex::from_u64(interrupted as u64 + 1),
            }),
        )
        .await?;

    // A start by the revert commits `Resumed` before the revert returns.
    let oplog = executor.stored_oplog(&worker_id).await;
    let revert = oplog
        .iter()
        .position(|entry| matches!(entry, OplogEntry::Revert { .. }))
        .expect("the revert is in the oplog");
    assert!(
        !oplog[revert..]
            .iter()
            .any(|entry| matches!(entry, OplogEntry::Resumed { .. })),
        "{oplog:#?}"
    );
    assert!(
        invocation_starts(&oplog, &pending_key).is_empty(),
        "{oplog:#?}"
    );
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Interrupted
    );

    executor.resume(&worker_id, false).await?;
    let oplog = wait_until_invocation_finished(&executor, &worker_id, &pending_key).await?;
    assert_eq!(
        invocation_starts(&oplog, &pending_key).len(),
        1,
        "{oplog:#?}"
    );
    Ok(())
}

/// A refused revert of an unloaded agent leaves the agent unloaded, so it does not start a queued
/// update. This holds for a cut refused before the stop and for a cut that `append_revert` refuses
/// after the revert stopped and retired the worker.
#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn refused_revert_of_an_unloaded_agent_does_not_start_queued_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_id!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Idle,
            std::time::Duration::from_secs(10),
        )
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id);

    // A revert without pending work unloads the idle agent and does not start it again.
    let cut = executor.oplog_max_index(&worker_id).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f3", data_value!())
        .await?;
    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
        )
        .await?;
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, true)
        .await?;
    assert!(!agent_is_started(&executor, &owned).await);

    let refused = executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: OplogIndex::NONE,
            }),
        )
        .await
        .expect_err("a cut before the create entry is refused");
    assert!(
        refused
            .to_string()
            .contains("Cannot revert a worker before the create oplog index"),
        "{refused}"
    );

    // A start by the revert marks the agent loading before the revert returns.
    assert!(!agent_is_started(&executor, &owned).await);

    let refused = executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: OplogIndex::from_u64(u64::MAX / 2),
            }),
        )
        .await
        .expect_err("a cut after the end of the oplog is refused");
    assert!(
        refused
            .to_string()
            .contains("Revert must retain an earlier oplog prefix"),
        "{refused}"
    );
    assert!(!agent_is_started(&executor, &owned).await);
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, ComponentRevision::INITIAL);
    assert_eq!(
        update_counts(&metadata),
        (1, 0, 0),
        "the manual update stays pending"
    );

    // The explicit resume runs the queued update. `UpdateTest` has no snapshot export, so the
    // manual update fails.
    executor.resume(&worker_id, false).await?;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            if update_counts(&metadata) == (0, 0, 1) {
                break anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await??;
    Ok(())
}

/// Whether the cached worker of the agent is loading or running.
async fn agent_is_started(executor: &TestWorkerExecutor, owned: &OwnedAgentId) -> bool {
    match executor.active_agent(owned).await {
        Some(active_agent) => {
            let worker = active_agent.primary();
            worker.is_loading() || worker.is_loaded().await
        }
        None => false,
    }
}

/// Starts an `UpdateTest` agent whose `f1` reports to `http_server`, and waits until it is idle.
async fn start_reporting_update_test(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentId,
    http_server: &TestHttpServer,
) -> anyhow::Result<AgentId> {
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Idle,
            std::time::Duration::from_secs(10),
        )
        .await?;
    Ok(worker_id)
}

/// Starts `f1` and blocks it at its first report, then enqueues `f3`, which stays pending behind
/// it. Gives the blocked report, the caller of `f1`, and the idempotency key of `f3`.
async fn queue_f3_behind_blocked_f1(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentId,
    http_server: &mut TestHttpServer,
) -> anyhow::Result<(
    F1Control,
    tokio::task::JoinHandle<anyhow::Result<AgentResult>>,
    IdempotencyKey,
)> {
    let mut f1_reached = http_server.f1_control(10).await;
    let f1 = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
                .await
        })
    };
    f1_reached.await_reached().await;
    let pending_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(component, agent_id, &pending_key, "f3", data_value!())
        .await?;
    Ok((f1_reached, f1, pending_key))
}

/// The positions of the `AgentInvocationStarted` entries of the invocation in `oplog`.
fn invocation_starts(oplog: &[OplogEntry], key: &IdempotencyKey) -> Vec<usize> {
    oplog
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            matches!(entry,
            OplogEntry::AgentInvocationStarted { idempotency_key, .. } if idempotency_key == key)
        })
        .map(|(position, _)| position)
        .collect()
}

/// Waits until the stored oplog has a finish after the start of the invocation, and gives that
/// oplog. Reading the stored oplog does not start the agent, so only the executor can run it.
async fn wait_until_invocation_finished(
    executor: &TestWorkerExecutor,
    worker_id: &AgentId,
    key: &IdempotencyKey,
) -> anyhow::Result<Vec<OplogEntry>> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let oplog = executor.stored_oplog(worker_id).await;
            if invocation_starts(&oplog, key).first().is_some_and(|start| {
                oplog[*start..]
                    .iter()
                    .any(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
            }) {
                break oplog;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the pending invocation {key} did not finish without a resume"))
}

/// A revert does not check the target of an automatic update whose strategy is not chosen, so a
/// component service that cannot give the target does not refuse the revert. The start after the
/// revert chooses the strategy and applies the update once the service gives the target.
#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn revert_to_an_automatic_update_without_a_strategy_ignores_its_unavailable_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(Outage::default());
    let wrapper_outage = outage.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new(move |inner| {
                Arc::new(FlakyComponentService {
                    inner,
                    outage: wrapper_outage.clone(),
                })
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_id!("UpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Idle,
            std::time::Duration::from_secs(10),
        )
        .await?;
    let before_update = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last()
        .unwrap()
        .oplog_index;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    outage.begin(updated_component.revision);
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    // The start writes the strategy entry after the admission entry, then fails to get the
    // target.
    let pending_updates = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let pending_updates = executor
                .get_oplog(&worker_id, before_update.next())
                .await?
                .into_iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
                .map(|entry| entry.oplog_index)
                .collect::<Vec<_>>();
            if pending_updates.len() >= 2 && outage.refused() > 0 {
                break anyhow::Ok(pending_updates);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await??;
    let admission = pending_updates[0];

    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: admission,
            }),
        )
        .await?;

    outage.end();
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            std::time::Duration::from_secs(30),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(update_counts(&metadata), (0, 1, 0));
    Ok(())
}

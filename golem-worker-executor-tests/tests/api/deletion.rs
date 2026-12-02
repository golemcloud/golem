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

use super::*;
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

/// Wallet, cancel and connect of an agent that does not exist, or that a delete has claimed,
/// answer as for a missing agent.
async fn assert_management_finds_no_agent(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    name: &str,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ConnectWorkerRequest, GetAgentWalletRequest, get_agent_wallet_response,
    };

    let wallet = executor
        .client
        .clone()
        .get_agent_wallet(GetAgentWalletRequest {
            agent_id: Some(agent.agent_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            environment_id: Some(agent.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
        })
        .await?
        .into_inner();
    let Some(get_agent_wallet_response::Result::Failure(error)) = wallet.result else {
        panic!("{name}: expected a wallet failure, got {:?}", wallet.result);
    };
    assert!(
        matches!(
            WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?,
            WorkerExecutorError::AgentNotFound { .. }
        ),
        "{name}"
    );

    let cancel = executor
        .cancel_invocation(agent, &InvocationId(uuid::Uuid::new_v4()))
        .await
        .unwrap_err();
    assert!(
        cancel.to_string().contains("AgentNotFound"),
        "{name}: {cancel}"
    );

    let connect = executor
        .client
        .clone()
        .connect_worker(ConnectWorkerRequest {
            agent_id: Some(agent.agent_id.into()),
            environment_id: Some(agent.environment_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
        })
        .await
        .unwrap_err();
    assert_eq!(connect.code(), tonic::Code::NotFound, "{name}: {connect:?}");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn wallet_cancel_and_connect_of_a_missing_or_deleted_agent_create_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let missing = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "management-missing"),
    );
    let deleted_id = agent_key!("Counter", "management-deleted");
    let deleted = executor
        .start_agent(&component.id, deleted_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &deleted_id, "increment", data_value!())
        .await?;
    let _ = get_agent_wallet_cards(&executor, &deleted.agent_id).await?;
    executor.delete_worker(&deleted).await?;

    for (name, agent) in [("missing", &missing), ("deleted", &deleted)] {
        assert!(
            executor.get_worker_metadata_opt(agent).await?.is_none(),
            "{name}"
        );

        assert_management_finds_no_agent(&executor, agent, name).await?;

        assert!(
            executor.get_worker_metadata_opt(agent).await?.is_none(),
            "{name}: a management path created the agent"
        );
    }
    Ok(())
}

/// A file read, listing, wallet, cancel or connect that meets a delete at any of its stages
/// answers as for a missing agent and never recreates the agent, also while the deleted
/// generation is still cached.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reads_and_management_racing_each_deletion_stage_find_no_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{
        assert_read_agent_not_found, file_system_node_is_not_found,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    for (name, gated_stage, fail_once) in [
        (
            "before-runtime-stopped",
            Some(WorkerDeletionStage::RuntimeStopped),
            None,
        ),
        (
            "before-durable-state-removed",
            Some(WorkerDeletionStage::DurableStateRemoved),
            None,
        ),
        (
            "before-cache-removed",
            Some(WorkerDeletionStage::CacheRemoved),
            None,
        ),
        (
            "cache-removal-failed",
            None,
            Some(WorkerDeletionStage::CacheRemoved),
        ),
    ] {
        let agent = executor
            .start_agent(
                &component.id,
                agent_key!("Inspection", name, "/a.txt", b"abc".to_vec(), false),
            )
            .await?;
        assert_eq!(
            executor.get_file_contents(&agent, "/a.txt").await?.as_ref(),
            b"abc",
            "{name}"
        );
        let owned = agent.clone();
        let hook = Arc::new(DeletionStageHook::new(
            owned.clone(),
            gated_stage,
            fail_once,
        ));
        executor.set_worker_deletion_hook(hook.clone());
        let deleting = tokio::spawn({
            let executor = executor.clone();
            let agent = agent.clone();
            async move { executor.delete_worker(&agent).await }
        });
        let mut deleting = Some(deleting);
        if gated_stage.is_some() {
            hook.wait_until_gated().await;
        } else {
            let result = deleting.take().unwrap().await?;
            assert!(result.is_err(), "{name}: injected failure ignored");
        }
        tokio::time::timeout(
            Duration::from_secs(10),
            assert_read_agent_not_found(&executor, &agent, "/a.txt"),
        )
        .await??;
        assert!(
            file_system_node_is_not_found(&executor, &agent, "/").await?,
            "{name}"
        );
        assert_management_finds_no_agent(&executor, &agent, name).await?;

        if let Some(deleting) = deleting {
            hook.release();
            tokio::time::timeout(Duration::from_secs(30), deleting).await???;
        }
        assert!(
            executor.get_worker_metadata_opt(&agent).await?.is_none(),
            "{name}: a read racing the delete recreated the agent"
        );
        assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
        assert!(
            executor.get_worker_metadata_opt(&agent).await?.is_none(),
            "{name}"
        );
    }
    Ok(())
}

/// A delete that fails before it removes durable state leaves the agent in place, so a read
/// keeps the deletion error instead of answering as for a missing agent, until a retried delete
/// removes the agent.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn reads_after_a_delete_failed_before_removing_state_keep_the_deletion_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{assert_read_agent_not_found, first_read_frame};
    use golem_api_grpc::proto::golem::workerexecutor::v1::get_file_contents_response;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = executor
        .start_agent(
            &component.id,
            agent_key!(
                "Inspection",
                "failed-delete",
                "/a.txt",
                b"abc".to_vec(),
                false
            ),
        )
        .await?;
    let owned = agent.clone();
    executor.set_worker_deletion_hook(Arc::new(DeletionStageHook::new(
        owned,
        None,
        Some(WorkerDeletionStage::DurableStateRemoved),
    )));
    assert!(executor.delete_worker(&agent).await.is_err());
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_some());

    let (frame, _) = first_read_frame(&executor, &agent, "/a.txt").await?;
    let Some(get_file_contents_response::Result::Failure(error)) = frame else {
        panic!("a read of an agent that still exists answered {frame:?}");
    };
    let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?;
    assert!(
        matches!(&error, WorkerExecutorError::InvalidRequest { details }
            if details.contains("being deleted")),
        "{error:?}"
    );

    executor.delete_worker(&agent).await?;
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_none());
    assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
    Ok(())
}

/// The same holds for an ephemeral agent whose delete failed while removing its durable state,
/// after the agent's runtime and status actor had stopped. The inspection gate that refuses to
/// make a read the agent's first start gives the deletion error instead of reading the stopped
/// status actor.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ephemeral_reads_after_a_delete_failed_before_removing_state_keep_the_deletion_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{assert_read_agent_not_found, first_read_frame};
    use golem_api_grpc::proto::golem::workerexecutor::v1::get_file_contents_response;
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = executor
        .create_unkeyed_agent(
            &component.id,
            None,
            agent_key!("EphemeralCounter", "failed-delete"),
            HashMap::new(),
        )
        .await?;
    let owned = agent.clone();

    // Armed once the delete reaches the durable state, so the failure lands in the removal of the
    // derived state, after the runtime stopped and before the oplog is deleted.
    let hook = Arc::new(DeletionStageHook::new(
        owned,
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let deleting = tokio::spawn({
        let executor = executor.clone();
        let agent = agent.clone();
        async move { executor.delete_worker(&agent).await }
    });
    tokio::time::timeout(Duration::from_secs(10), hook.wait_until_gated()).await?;
    faults.fail(
        "remove",
        1,
        KeyValueStorageError::Other("injected: key-value storage unavailable".to_string()),
    );
    hook.release();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), deleting)
            .await??
            .is_err(),
        "the injected failure has to fail the first delete"
    );
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_some());

    let (frame, _) = first_read_frame(&executor, &agent, "/a.txt").await?;
    let Some(get_file_contents_response::Result::Failure(error)) = frame else {
        panic!("a read of an agent that still exists answered {frame:?}");
    };
    let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?;
    assert!(
        matches!(&error, WorkerExecutorError::InvalidRequest { details }
            if details.contains("being deleted")),
        "{error:?}"
    );

    executor.delete_worker(&agent).await?;
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_none());
    assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
    Ok(())
}

/// A wallet read that waits behind guest work when a delete claims the agent answers as for a
/// missing agent, not with the deletion's failure. A file read and a listing do not wait behind the
/// guest work, and answer the same way once the delete claimed the agent.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn a_wallet_read_waiting_behind_guest_work_when_a_delete_starts_finds_no_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use crate::filesystem_inspection::{
        assert_read_agent_not_found, file_system_node_is_not_found,
    };
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        GetAgentWalletRequest, get_agent_wallet_response,
    };
    use golem_common::model::agent::AgentFileSystemNodeKind;
    use golem_common::model::oplog::PublicAgentInvocation;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let parsed = agent_key!("Inspection", "queued", "/a.txt", b"abc".to_vec(), false);
    let agent = executor.start_agent(&component.id, parsed.clone()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &parsed,
            "replace",
            data_value!("/a.txt", b"abc".to_vec(), 0u64),
        )
        .await?;
    let before = executor.oplog_max_index(&agent).await?;
    let blocking = {
        let executor = executor.clone();
        let component = component.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &parsed,
                    "replace",
                    data_value!("/a.txt", b"def".to_vec(), 60_000u64),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&agent, before.next()).await.unwrap();
            if oplog.iter().any(|entry| {
                matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(parameters)
                if matches!(parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(_)))
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;

    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(10),
            executor.get_file_contents(&agent, "/a.txt")
        )
        .await??
        .as_ref(),
        b"abc"
    );
    let listing = tokio::time::timeout(
        Duration::from_secs(10),
        executor.get_file_system_node(&agent, "/"),
    )
    .await??;
    assert!(
        listing
            .iter()
            .any(|node| node.name == "a.txt" && node.kind == AgentFileSystemNodeKind::File),
        "{listing:?}"
    );
    let wallet = tokio::spawn({
        let executor = executor.clone();
        let agent = agent.clone();
        async move {
            executor
                .client
                .clone()
                .get_agent_wallet(GetAgentWalletRequest {
                    agent_id: Some(agent.agent_id.into()),
                    component_owner_account_id: Some(executor.context.account_id.into()),
                    environment_id: Some(executor.context.default_environment_id.into()),
                    auth_ctx: Some(executor.auth_ctx().into()),
                    caller: Some(callers::anonymous().into()),
                })
                .await
        }
    });
    let worker = executor
        .active_agents()
        .try_get(&agent.clone())
        .await
        .expect("the agent is resident");
    tokio::time::timeout(Duration::from_secs(10), async {
        while worker.queued_command_count_for_test().await < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        !wallet.is_finished(),
        "the wallet read must wait behind the blocking invocation"
    );

    executor.delete_worker(&agent).await?;

    assert_read_agent_not_found(&executor, &agent, "/a.txt").await?;
    assert!(file_system_node_is_not_found(&executor, &agent, "/").await?);
    let wallet = wallet.await??.into_inner();
    let Some(get_agent_wallet_response::Result::Failure(error)) = wallet.result else {
        panic!("expected a wallet failure, got {:?}", wallet.result);
    };
    let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?;
    assert!(
        matches!(error, WorkerExecutorError::AgentNotFound { .. }),
        "{error:?}"
    );
    let _ = blocking.await?;
    assert!(executor.get_worker_metadata_opt(&agent).await?.is_none());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn delete_interrupts_long_rpc_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let unique_id = context.redis_prefix();
    let agent_id = agent_key!("TestAgent", unique_id);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_agent(
            &component,
            &agent_id,
            "longRpcCall",
            data_value!(600000f64), // 10 minutes
        )
        .await?;

    tokio::time::sleep(Duration::from_secs(10)).await;
    executor.delete_worker(&worker_id).await?;

    let metadata = executor.get_worker_metadata(&worker_id).await;
    assert!(metadata.is_err());

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "delete-worker-1");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    let metadata1 = executor.get_worker_metadata(&worker_id).await;

    let (cursor1, values1) = executor
        .get_workers_metadata(
            &worker_id.environment_id,
            &counter_id.agent_type,
            Some(AgentFilter::new_key(
                StringFilterComparator::Equal,
                counter_id.to_string(),
            )),
            ScanCursor::default(),
            10,
            true,
        )
        .await?;

    executor.delete_worker(&worker_id).await?;

    let metadata2 = executor.get_worker_metadata(&worker_id).await;

    assert_eq!(values1.len(), 1);
    assert!(cursor1.is_none());
    assert!(metadata1.is_ok());
    assert!(metadata2.is_err());
    Ok(())
}

/// A delete that arrives while the agent is still initializing waits for the initialization to
/// publish a runtime, then claims and deletes that runtime once.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_during_initialization_deletes_the_initialized_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "delete-during-initialization");
    let worker_id = crate::agent::keyed_agent_id(component.environment_id, &counter_id);
    let hook = Arc::new(DeletionStageHook::new(
        OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id),
        None,
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let mut gate = executor
        .gate_next_agent_initialization_enqueue(&worker_id.agent_id)
        .await;

    let starting_executor = executor.clone();
    let component_id = component.id;
    let starting = tokio::spawn(async move {
        starting_executor
            .start_agent(&component_id, counter_id)
            .await
    });
    gate.entered().await;
    let deleting_executor = executor.clone();
    let deleting_worker_id = worker_id.clone();
    let deleting =
        tokio::spawn(async move { deleting_executor.delete_worker(&deleting_worker_id).await });
    drop(gate);

    // The start may also observe the deletion that follows its initialization.
    if let Err(error) = starting.await? {
        assert!(error.to_string().contains("being deleted"), "{error}");
    }
    deleting.await??;
    assert_eq!(hook.claims(), (1, 1));
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_nonexistent_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "delete-nonexistent-1");
    let worker_id = crate::agent::keyed_agent_id(component.environment_id, &counter_id);

    let result = executor
        .delete_worker_with_fingerprint(
            &worker_id,
            golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
        )
        .await;

    let err = result.expect_err("Deleting a non-existent worker should fail");
    let err_msg = format!("{err:?}");
    assert!(
        err_msg.contains("AgentNotFound"),
        "Expected AgentNotFound error, got: {err_msg}"
    );
    let owned_agent_id = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&owned_agent_id).await.is_err());
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "create"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "create_fresh"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "open"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "get_last_index"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "commit"),
        0
    );
    assert_eq!(
        executor.oplog_service_call_count(&worker_id.agent_id, "read_exact"),
        0
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_missing_source_does_not_construct_either_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "missing-fork-source"),
    );
    let target = crate::fork::fresh_fork_target(&source);
    let error = crate::fork::fork_worker_to(&executor, &source, &target, OplogIndex::from_u64(2))
        .await
        .expect_err("fork must not create a missing source");
    assert!(format!("{error:?}").contains("AgentNotFound"));
    for agent in [&source, &target] {
        assert!(!executor.worker_is_cached(agent).await);
        assert!(executor.get_worker_metadata(agent).await.is_err());
        for api in ["create", "create_fresh", "open", "commit"] {
            assert_eq!(executor.oplog_service_call_count(&agent.agent_id, api), 0);
        }
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn fork_source_lifecycle_blocks_deletion_until_history_copy_finishes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_worker_executor::services::{HasOplog, HasOplogService};

    let context = TestContext::new(last_unique_id);
    let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_worker_service(&worker_service),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source_name = agent_key!("Counter", "fork-source-locked");
    let source = executor
        .start_agent(&component.id, source_name.clone())
        .await?;
    for expected in [1, 2] {
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &source_name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            expected
        );
    }
    let owned = source.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let cut = worker.oplog().current_oplog_index().await;
    let target = crate::fork::fresh_fork_target(&source);
    let service = worker.oplog_service();
    let target_guard = service.lock_lifecycle(&target.agent_id).await;
    let (copy_entered, release_copy) =
        executor.gate_next_oplog_read(&source.agent_id, OplogIndex::INITIAL);
    let fork = tokio::spawn({
        let executor = executor.clone();
        let source = source.clone();
        let target = target.clone();
        async move { crate::fork::fork_worker_to(&executor, &source, &target, cut).await }
    });
    tokio::time::timeout(Duration::from_secs(10), copy_entered).await??;
    let hook = Arc::new(DeletionStageHook::new(
        owned.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());
    let mut deleting = tokio::spawn({
        let executor = executor.clone();
        let source = source.clone();
        async move { executor.delete_worker(&source).await }
    });
    hook.wait_until_gated().await;
    hook.release();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut deleting)
            .await
            .is_err()
    );
    assert_eq!(hook.calls(WorkerDeletionStage::CacheRemoved), 0);
    release_copy.send(()).unwrap();
    // Once the hidden copy is complete, deletion must not wait for target publication.
    tokio::time::timeout(Duration::from_secs(10), deleting).await???;
    assert!(!fork.is_finished());
    drop(target_guard);
    fork.await??;
    assert!(executor.get_worker_metadata(&source).await.is_err());
    assert_eq!(
        crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &target,
            None,
            "increment",
            data_value!()
        )
        .await?
        .into_typed::<u32>()?,
        3
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn deletion_joins_removed_shell_status_actor_before_storage_removal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    use golem_common::model::invocation_context::TraceId;
    use golem_common::model::oplog::{OplogEntry, OplogPayload};
    use golem_worker_executor::services::{HasOplog, UsesAllDeps};
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };
    use golem_worker_executor::worker::Worker;

    for drop_old_shell in [true, false] {
        let context = TestContext::new(last_unique_id);
        let faults = KeyValueStorageFaults::default();
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_key_value_storage: Some(Arc::new({
                    let faults = faults.clone();
                    move |storage| {
                        Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
                    }
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let agent = agent_key!("Counter", "removed-shell-status");
        let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
        executor
            .invoke_and_await_agent(&component, &agent, "increment", data_value!())
            .await?;
        let owned = worker_id.clone();
        let old = executor.active_agent(&owned).await.unwrap().primary();
        let all = old.all().clone();
        let old_oplog = old.oplog();
        tokio::time::timeout(Duration::from_secs(10), async {
            while executor.worker_is_loaded(&owned).await {
                if executor.stop_worker_if_idle(&owned).await? {
                    break;
                }
                tokio::task::yield_now().await;
            }
            anyhow::Ok(())
        })
        .await??;

        faults.apply_before_failing();
        let gate = faults.gate_next(
            "add",
            KeyValueStorageError::Other("injected late recovery-index write failure".into()),
        );
        let pending = tokio::spawn({
            let old = old.clone();
            async move {
                old.add_and_commit_oplog(OplogEntry::pending_agent_invocation(
                    None,
                    golem_common::model::InvocationId(uuid::Uuid::new_v4()),
                    Box::new(InvocationRequestOperation::SaveSnapshot),
                    OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
                        caller: callers::anonymous(),
                    })),
                    TraceId::generate(),
                    Vec::new(),
                    Vec::new(),
                ))
                .await
            }
        });
        gate.entered().await;
        executor.retire_unloaded_worker(&owned).await?;
        let new = Worker::get_or_create_suspended(
            &all,
            &owned,
            None,
            Vec::new(),
            None,
            None,
            &InvocationContextStack::fresh(),
            callers::anonymous(),
        )
        .await?;
        assert!(!Arc::ptr_eq(&old, &new));
        assert!(std::ptr::eq(
            old_oplog.task_owner().unwrap(),
            new.oplog().task_owner().unwrap(),
        ));
        let old_weak = Arc::downgrade(&old);
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let mut retained_old = Some(old);
        if drop_old_shell {
            drop(retained_old.take());
            tokio::time::timeout(Duration::from_secs(5), async {
                while old_weak.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }

        let hook = Arc::new(DeletionStageHook::new(owned.clone(), None, None));
        executor.set_worker_deletion_hook(hook.clone());
        let mut deleting = tokio::spawn({
            let executor = executor.clone();
            let worker_id = worker_id.clone();
            async move { executor.delete_worker(&worker_id).await }
        });
        hook.wait_for_claims(1).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut deleting)
                .await
                .is_err()
        );
        assert_eq!(hook.calls(WorkerDeletionStage::CacheRemoved), 0);
        gate.release();
        let failure = deleting.await?.unwrap_err().to_string();
        assert!(failure.contains("status"), "{failure}");
        assert!(executor.worker_is_cached(&owned).await);
        executor.get_worker_metadata(&worker_id).await?;
        let metadata = Worker::get_latest_metadata(&all, &owned).await?.unwrap();
        let reconstructed =
            golem_worker_executor::worker::status::calculate_last_known_status_with_checkpoint(
                &all,
                &owned,
                metadata.fingerprint,
                metadata.agent_mode,
                None,
            )
            .await
            .map_err(anyhow::Error::msg)?
            .unwrap();
        assert_eq!(metadata.last_known_status, reconstructed);

        // The old attempt keeps its error, but all old writes have finished. An explicit retry
        // can now remove the persisted generation without a late actor restoring its index.
        executor.delete_worker(&worker_id).await?;
        assert!(!executor.worker_is_cached(&owned).await);
        assert!(executor.get_worker_metadata(&worker_id).await.is_err());
        assert!(Worker::get_latest_metadata(&all, &owned).await?.is_none());
        assert_eq!(hook.calls(WorkerDeletionStage::OwnedWorkJoined), 1);
        // Keeping the old shell alive retains its failed stop result across the explicit retry.
        assert_eq!(old_weak.upgrade().is_some(), !drop_old_shell);
        drop(retained_old);
    }
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn concurrent_deletes_share_worker_owned_completion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", "concurrent-delete-completion");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let fingerprint = executor.get_worker_metadata(&worker_id).await?.fingerprint;
    let owned_agent_id = worker_id.clone();
    let hook = Arc::new(DeletionStageHook::new(
        owned_agent_id.clone(),
        Some(WorkerDeletionStage::CacheRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(hook.clone());

    let initiating_executor = executor.clone();
    let initiating_worker_id = worker_id.clone();
    let initiator = tokio::spawn(async move {
        initiating_executor
            .delete_worker_with_fingerprint(&initiating_worker_id, fingerprint)
            .await
    });
    hook.wait_until_gated().await;
    initiator.abort();
    assert!(initiator.await.unwrap_err().is_cancelled());
    assert!(executor.worker_is_cached(&owned_agent_id).await);
    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(executor.worker_is_cached(&owned_agent_id).await);

    let first_executor = executor.clone();
    let first_worker_id = worker_id.clone();
    let first = tokio::spawn(async move {
        first_executor
            .delete_worker_with_fingerprint(&first_worker_id, fingerprint)
            .await
    });
    let second_executor = executor.clone();
    let second_worker_id = worker_id.clone();
    let second = tokio::spawn(async move {
        second_executor
            .delete_worker_with_fingerprint(&second_worker_id, fingerprint)
            .await
    });
    hook.wait_for_claims(3).await;
    assert_eq!(hook.claims(), (3, 1));
    assert!(!first.is_finished());
    assert!(!second.is_finished());

    hook.release();
    first.await??;
    second.await??;

    for stage in [
        WorkerDeletionStage::ExecutionFenced,
        WorkerDeletionStage::BarriersClosed,
        WorkerDeletionStage::RuntimeStopped,
        WorkerDeletionStage::StreamsCleaned,
        WorkerDeletionStage::DurableStateRemoved,
        WorkerDeletionStage::CacheRemoved,
    ] {
        assert_eq!(hook.calls(stage), 1, "unexpected calls for {stage:?}");
    }
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_reacquires_the_same_generation_retired_before_claim(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!(
        "InstantiationGrowthCounter",
        "delete-reacquires-retired-generation"
    );
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    executor
        .invoke_agent(
            &component,
            &agent_id,
            "delayed_increment",
            data_value!(30_000u64),
        )
        .await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(10))
        .await?;
    executor.interrupt(&worker_id).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned_agent_id).await {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let hook = Arc::new(BeforeDeletionClaimHook::new(owned_agent_id.clone()));
    executor.set_worker_deletion_hook(hook.clone());

    let deleting_executor = executor.clone();
    let deleting_worker_id = worker_id.clone();
    let deleting =
        tokio::spawn(async move { deleting_executor.delete_worker(&deleting_worker_id).await });
    hook.wait_until_gated().await;

    executor.retire_unloaded_worker(&owned_agent_id).await?;
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    hook.release();
    deleting.await??;

    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn stale_delete_does_not_follow_its_agent_id_to_a_replacement_generation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let counter_id = agent_key!("Counter", "stale-delete-replacement");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    let original = executor.get_worker_metadata(&worker_id).await?;
    let owned_agent_id = worker_id.clone();
    let hook = Arc::new(BeforeDeletionClaimHook::new(owned_agent_id));
    executor.set_worker_deletion_hook(hook.clone());

    let stale_executor = executor.clone();
    let stale_worker_id = worker_id.clone();
    let stale_delete =
        tokio::spawn(async move { stale_executor.delete_worker(&stale_worker_id).await });
    hook.wait_until_gated().await;

    executor.delete_worker(&worker_id).await?;
    assert!(!executor.worker_is_cached(&worker_id.clone()).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    executor
        .start_agent(&component.id, counter_id.clone())
        .await?;
    let replacement = executor.get_worker_metadata(&worker_id).await?;
    assert_ne!(replacement.fingerprint, original.fingerprint);

    hook.release();
    stale_delete.await??;

    // A dispatch admitted by the service before replacement, or retried after a lost delete
    // reply, must keep the original fingerprint rather than capture the replacement's.
    let stale_request = golem_api_grpc::proto::golem::workerexecutor::v1::DeleteWorkerRequest {
        agent_id: Some(worker_id.agent_id.into()),
        environment_id: Some(worker_id.environment_id.into()),
        auth_ctx: Some(AuthCtx::System.into()),
        caller: Some(callers::anonymous().into()),
        expected_fingerprint: Some(original.fingerprint.0.into()),
    };
    for _ in 0..2 {
        let response = executor
            .client
            .clone()
            .delete_worker(stale_request.clone())
            .await?
            .into_inner();
        let Some(golem_api_grpc::proto::golem::workerexecutor::v1::delete_worker_response::Result::Failure(error)) = response.result else {
            bail!("a stale deletion did not refuse the replacement");
        };
        assert!(matches!(
            WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
            WorkerExecutorError::AgentNotFound { .. }
        ));
    }

    let after_stale_delete = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(after_stale_delete.fingerprint, replacement.fingerprint);
    let result = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 1);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn failed_delete_is_shared_and_one_retry_resumes_completed_stages(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", "retry-delete-completion");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let owned_agent_id = worker_id.clone();
    let hook = Arc::new(DeletionStageHook::new(
        owned_agent_id.clone(),
        Some(WorkerDeletionStage::ExecutionFenced),
        Some(WorkerDeletionStage::DurableStateRemoved),
    ));
    executor.set_worker_deletion_hook(hook.clone());

    let first_executor = executor.clone();
    let first_worker_id = worker_id.clone();
    let first = tokio::spawn(async move { first_executor.delete_worker(&first_worker_id).await });
    hook.wait_until_gated().await;
    let second_executor = executor.clone();
    let second_worker_id = worker_id.clone();
    let second =
        tokio::spawn(async move { second_executor.delete_worker(&second_worker_id).await });
    hook.wait_for_claims(2).await;
    assert_eq!(hook.claims(), (2, 1));
    hook.release();

    let first_error = first.await?.unwrap_err().to_string();
    let second_error = second.await?.unwrap_err().to_string();
    assert_eq!(first_error, second_error);
    assert!(first_error.contains("injected worker deletion stage failure"));
    assert!(executor.worker_is_cached(&owned_agent_id).await);

    let retry_hook = Arc::new(DeletionStageHook::new(
        owned_agent_id.clone(),
        Some(WorkerDeletionStage::DurableStateRemoved),
        None,
    ));
    executor.set_worker_deletion_hook(retry_hook.clone());
    let retry_a_executor = executor.clone();
    let retry_a_worker_id = worker_id.clone();
    let retry_a =
        tokio::spawn(async move { retry_a_executor.delete_worker(&retry_a_worker_id).await });
    retry_hook.wait_until_gated().await;
    let retry_b_executor = executor.clone();
    let retry_b_worker_id = worker_id.clone();
    let retry_b =
        tokio::spawn(async move { retry_b_executor.delete_worker(&retry_b_worker_id).await });
    retry_hook.wait_for_claims(2).await;
    assert_eq!(retry_hook.claims(), (2, 1));
    retry_hook.release();
    retry_a.await??;
    retry_b.await??;

    for stage in [
        WorkerDeletionStage::ExecutionFenced,
        WorkerDeletionStage::BarriersClosed,
        WorkerDeletionStage::RuntimeStopped,
        WorkerDeletionStage::StreamsCleaned,
    ] {
        assert_eq!(hook.calls(stage), 1, "completed stage reran: {stage:?}");
    }
    assert_eq!(hook.calls(WorkerDeletionStage::DurableStateRemoved), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::CacheRemoved), 0);
    assert_eq!(
        retry_hook.calls(WorkerDeletionStage::DurableStateRemoved),
        1
    );
    assert_eq!(retry_hook.calls(WorkerDeletionStage::CacheRemoved), 1);
    assert!(!executor.worker_is_cached(&owned_agent_id).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn deletion_retry_joins_timed_out_cleanup_before_removing_storage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(3600);
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("Counter", "delete-cleanup-timeout");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    let owned = worker_id.clone();
    assert!(executor.worker_is_loaded(&owned).await);
    let mut hook = DeletionStageHook::new(owned.clone(), None, None);
    hook.cleanup_gate = true;
    hook.cleanup_timeout = Some(Duration::from_millis(50));
    let hook = Arc::new(hook);
    executor.set_worker_deletion_hook(hook.clone());

    let first_executor = executor.clone();
    let first_id = worker_id.clone();
    let first = tokio::spawn(async move { first_executor.delete_worker(&first_id).await });
    hook.cleanup_entered.acquire().await?.forget();
    let original_error = first.await?.unwrap_err().to_string();
    assert!(
        original_error.contains("unload deadline"),
        "{original_error}"
    );
    assert!(executor.worker_is_cached(&owned).await);
    executor.get_worker_metadata(&worker_id).await?;

    let retry_executor = executor.clone();
    let retry_id = worker_id.clone();
    let retry = tokio::spawn(async move { retry_executor.delete_worker(&retry_id).await });
    hook.wait_for_claims(2).await;
    retry.abort();
    assert!(retry.await.unwrap_err().is_cancelled());
    let a_executor = executor.clone();
    let a_id = worker_id.clone();
    let mut retry_a = tokio::spawn(async move { a_executor.delete_worker(&a_id).await });
    let b_executor = executor.clone();
    let b_id = worker_id.clone();
    let retry_b = tokio::spawn(async move { b_executor.delete_worker(&b_id).await });
    hook.wait_for_claims(2).await;
    assert_eq!(hook.claims(), (4, 2));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut retry_a)
            .await
            .is_err()
    );
    assert!(!retry_b.is_finished());
    assert_eq!(hook.calls(WorkerDeletionStage::DurableStateRemoved), 0);
    assert!(executor.worker_is_cached(&owned).await);
    executor.retire_unloaded_worker(&owned).await?;
    assert!(executor.worker_is_cached(&owned).await);
    executor.get_worker_metadata(&worker_id).await?;

    hook.cleanup_release.add_permits(1);
    retry_a.await??;
    retry_b.await??;
    assert_eq!(hook.cleanup_calls.load(Ordering::Acquire), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::ExecutionFenced), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::BarriersClosed), 1);
    assert_eq!(hook.calls(WorkerDeletionStage::RuntimeStopped), 2);
    assert_eq!(hook.calls(WorkerDeletionStage::DurableStateRemoved), 1);
    assert!(!executor.worker_is_cached(&owned).await);
    assert!(executor.get_worker_metadata(&worker_id).await.is_err());
    let first_result = hook.first_result.lock().unwrap().take().unwrap();
    let late_error = first_result.await.unwrap_err().to_string();
    assert!(late_error.contains("unload deadline"), "{late_error}");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn create_invoke_delete_create_invoke(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "delete-recreate-test");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r1 = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;
    assert_eq!(r1.into_typed::<u32>()?, 1);

    let key = IdempotencyKey::fresh();
    let r2 = executor
        .invoke_and_await_agent_with_key(&component, &counter_id, &key, "increment", data_value!())
        .await?;
    assert_eq!(r2.into_typed::<u32>()?, 2);
    let deleted_invocation = executor
        .external_invocation_key(&worker_id.agent_id, &key, "increment")
        .await?;

    executor.delete_worker(&worker_id).await?;

    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    // The key names a new invocation of the new incarnation, so it runs instead of returning
    // the deleted agent's result.
    let r3 = executor
        .invoke_and_await_agent_with_key(&component, &counter_id, &key, "increment", data_value!())
        .await?;
    assert_eq!(r3.into_typed::<u32>()?, 1);
    let recreated_invocation = executor
        .external_invocation_key(&worker_id.agent_id, &key, "increment")
        .await?;
    assert_ne!(recreated_invocation, deleted_invocation);
    let started = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match started.invocation {
                golem_common::model::oplog::PublicAgentInvocation::AgentMethodInvocation(
                    method,
                ) => Some(method.invocation_id),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(started, vec![recreated_invocation]);

    executor.check_oplog_is_queryable(&worker_id).await?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn recreating_a_worker_after_it_got_deleted_with_a_different_version(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let counter_id = agent_key!("Counter", "recreate-after-delete");
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r1 = executor
        .invoke_and_await_agent(&component, &counter_id, "increment", data_value!())
        .await?;

    // Updating the component with an incompatible new version that also has a "counter" agent
    // but with different methods (get-value -> string instead of increment -> u32)
    executor
        .update_component(&component.id, "golem_it_agent_rpc_rust_release")
        .await?;

    // Deleting the first instance
    executor.delete_worker(&worker_id).await?;

    // Recreate the same agent (same type name and constructor params) on the updated component
    let worker_id = executor
        .start_agent(&component.id, counter_id.clone())
        .await?;

    let r2 = executor
        .invoke_and_await_agent(&component, &counter_id, "get_value", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert_eq!(r1.into_typed::<u32>()?, 1);
    assert_eq!(r2.into_typed::<String>()?, "counter-recreate-after-delete");
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn delete_worker_during_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clock", "delete-worker-during-invocation");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    info!("Enqueuing invocations");
    // Enqueuing a large number of invocations, each sleeping for 2 seconds
    for _ in 0..25 {
        executor
            .invoke_agent(&component, &agent_id, "sleep", data_value!(2u64))
            .await?;
    }

    executor
        .wait_for_status(&worker_id, AgentStatus::Running, Duration::from_secs(2))
        .await?;

    info!("Deleting the worker");
    executor.delete_worker(&worker_id).await?;

    info!("Invoking again");
    // Invoke it one more time - it should create a new instance and return successfully
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "sleep", data_value!(1u64))
        .await?;

    let metadata = executor.get_worker_metadata(&worker_id).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    // `sleep` returns `Result<(), String>`; in the schema-native model the unit
    // `()` ok branch carries no payload (`result<_, string>`), so the `Ok`
    // payload is `None`.
    assert_eq!(
        result_value,
        SchemaValue::Result(ResultValuePayload::Ok { value: None })
    );
    assert_eq!(metadata.pending_invocation_count, 0);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("120s")]
async fn invoking_worker_while_its_getting_deleted_works(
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

    let agent_id = agent_key!("RpcGlobalState", "worker");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Spawns a task that repeatedly invokes inc_global_by(1) and checks the counter.
    // Exits when either:
    // - the counter resets (worker was deleted and recreated), or
    // - an invocation fails (caught the deletion in-flight)
    let invoking_task = {
        let executor = executor.clone();
        let component_clone = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(async move {
            let mut expected_counter: u64 = 0;
            let mut iteration: u64 = 0;
            loop {
                iteration += 1;
                match executor
                    .invoke_and_await_agent(
                        &component_clone,
                        &agent_id,
                        "inc_global_by",
                        data_value!(1u64),
                    )
                    .await
                {
                    Ok(_) => {
                        expected_counter += 1;
                    }
                    Err(error) => {
                        break Err(error);
                    }
                }

                match executor
                    .invoke_and_await_agent(
                        &component_clone,
                        &agent_id,
                        "get_global_value",
                        data_value!(),
                    )
                    .await
                {
                    Ok(result) => {
                        let value = result.into_typed::<u64>();
                        match value {
                            Ok(v) => {
                                if v < expected_counter {
                                    break Ok(());
                                }
                                expected_counter = v;
                            }
                            other => {
                                tracing::warn!(iteration, expected_counter, value = ?other, "Unexpected value while checking global counter")
                            }
                        }
                    }
                    Err(error) => {
                        break Err(error);
                    }
                }
            }
        })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    let deleting_task_cancel_token = CancellationToken::new();
    {
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        let deleting_task_cancel_token = deleting_task_cancel_token.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = deleting_task_cancel_token.cancelled() => {
                        break
                    },
                    result = executor.delete_worker(&worker_id) => {
                        let _ = result;
                    }
                }
            }
        })
    };

    let _invocation_result = invoking_task.await?;
    deleting_task_cancel_token.cancel();

    // Either the counter reset was detected (Ok) or the invocation failed (Err).
    // Both are valid outcomes of invoking while deleting.
    Ok(())
}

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
use golem_common::base_model::sealed_id::{SealedId, SealedIdKind, SealedIdOwner, SealingKeyRing};
use golem_test_framework::dsl::within;
use golem_worker_executor::services::promise::promise_namespace_of;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::storage::keyvalue::{KeyValueStorage, KeyValueStorageLabelledApi};
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

/// How long a test waits for an agent to suspend on its promise, or to become idle after it.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the executor checks a blocked guest for suspension in the tests that wait for it to
/// suspend. The default interval equals [`STATUS_TIMEOUT`].
const SUSPEND_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// How long a deletion that must wait for a paused promise write is watched for finishing early.
const DELETION_HOLD_WINDOW: Duration = Duration::from_secs(3);

/// Tells the test when a deletion reaches the removal of the durable state.
struct DurableStateRemovalReached(Arc<tokio::sync::Notify>);

#[async_trait]
impl WorkerDeletionHook for DurableStateRemovalReached {
    async fn before_stage(
        &self,
        _owned_agent_id: &OwnedAgentId,
        stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        if stage == WorkerDeletionStage::DurableStateRemoved {
            self.0.notify_one();
        }
        Ok(())
    }
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn promise(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // The executor checks a blocked guest for suspension after `wait_suspend_grace` and then
    // every `wait_suspend_check_interval`. The default interval equals the wait for Suspended
    // below, so a guest that blocks after the first check would never suspend in time.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = SUSPEND_CHECK_INTERVAL;
            })),
            ..Default::default()
        },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", "promise-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let promise_data = crate::raw_params(vec![promise_id_value.clone()]);

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let promise_data_clone = promise_data.clone();

    let mut fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "await_promise",
                    promise_data_clone,
                )
                .await
        }
        .in_current_span(),
    );

    info!("Waiting for worker to be suspended on promise");

    tokio::select! {
        result = &mut fiber => {
            let invoke_result = result??;
            return Err(anyhow!("await_promise returned immediately instead of suspending: {:?}", invoke_result));
        }
        status = executor.wait_for_status(&worker_id, AgentStatus::Suspended, STATUS_TIMEOUT) => {
            status?;
        }
    }

    info!("Completing promise to resume worker");

    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            vec![42],
        )
        .await?;

    let result = fiber.await??;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(result.into_typed::<Vec<u8>>()?, vec![42]);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn promise_of_a_deleted_incarnation_does_not_reach_the_recreated_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let storage: Arc<Mutex<Option<Arc<dyn KeyValueStorage + Send + Sync>>>> = Arc::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = SUSPEND_CHECK_INTERVAL;
            })),
            wrap_key_value_storage: Some(Arc::new({
                let storage = storage.clone();
                move |inner| {
                    *storage.lock().unwrap() = Some(inner.clone());
                    inner
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let storage = storage
        .lock()
        .unwrap()
        .clone()
        .expect("the executor uses key-value storage");

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", "promise-incarnations");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let old_promise_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let old_promise_id = promise_id_from_value(&old_promise_value);
    // A completed promise has both its pending and its completed row.
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &old_promise_id,
            vec![0],
        )
        .await?;
    let old_namespace = promise_namespace_of(&worker_id, old_promise_id.fingerprint);
    assert!(
        !storage
            .with("test", "keys")
            .keys(old_namespace.clone())
            .await
            .map_err(|e| anyhow!(e))?
            .is_empty()
    );

    executor.delete_worker(&worker_id).await?;
    assert_eq!(
        storage
            .with("test", "keys")
            .keys(old_namespace)
            .await
            .map_err(|e| anyhow!(e))?,
        Vec::<String>::new(),
        "delete must remove the deleted incarnation's promises"
    );

    // Before any re-creation, the deleted incarnation's promise is gone from storage.
    let error = executor
        .complete_promise(
            &executor.context.default_environment_id,
            &old_promise_id,
            vec![1],
        )
        .await
        .expect_err("completing a promise of a deleted agent must fail");
    assert!(
        format!("{error:?}").contains("PromiseNotFound"),
        "unexpected error: {error:?}"
    );

    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let new_promise_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let new_promise_id = promise_id_from_value(&new_promise_value);
    assert_eq!(new_promise_id.agent_id, old_promise_id.agent_id);
    assert_ne!(new_promise_id.fingerprint, old_promise_id.fingerprint);

    // The new incarnation restarts its oplog, so its promises can reuse the deleted
    // incarnation's oplog indexes. An ID that differs from the new promise only in the
    // fingerprint must not reach it. A sealed ID of the deleted incarnation with the new
    // promise's number opens to exactly that ID: sealing keeps the deleted incarnation's
    // fingerprint, so the owner's fingerprint check refuses it.
    let ring = SealingKeyRing::new([(1, [0x5a; 32])])?;
    let sealed = ring.seal(&SealedId::new(
        SealedIdOwner::Agent {
            environment_id: executor.context.default_environment_id,
            agent_id: old_promise_id.agent_id,
            fingerprint: old_promise_id.fingerprint,
        },
        SealedIdKind::Promise,
        new_promise_id.oplog_idx.as_u64(),
    ))?;
    let opened = ring.open(SealedIdKind::Promise, &sealed)?;
    let SealedIdOwner::Agent {
        agent_id: opened_agent_id,
        fingerprint: opened_fingerprint,
        ..
    } = opened.owner()
    else {
        bail!("a sealed agent owner opened as {:?}", opened.owner());
    };
    let colliding_promise_id = PromiseId {
        agent_id: opened_agent_id,
        fingerprint: opened_fingerprint,
        oplog_idx: OplogIndex::from_u64(opened.number()),
    };
    assert_eq!(
        colliding_promise_id,
        PromiseId {
            fingerprint: old_promise_id.fingerprint,
            ..new_promise_id.clone()
        },
        "the sealed ID keeps the deleted incarnation's fingerprint and the new promise's number"
    );
    for promise_id in [&old_promise_id, &colliding_promise_id] {
        let error = executor
            .complete_promise(
                &executor.context.default_environment_id,
                promise_id,
                vec![1],
            )
            .await
            .expect_err("an old incarnation's promise ID must not complete the new promise");
        assert!(
            format!("{error:?}").contains("PromiseNotFound"),
            "unexpected error for {promise_id}: {error:?}"
        );
    }

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let mut fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "await_promise",
                    crate::raw_params(vec![new_promise_value]),
                )
                .await
        }
        .in_current_span(),
    );
    tokio::select! {
        result = &mut fiber => {
            return Err(anyhow!("the new promise was not pending: {:?}", result??));
        }
        status = executor.wait_for_status(&worker_id, AgentStatus::Suspended, STATUS_TIMEOUT) => {
            status?;
        }
    }
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &new_promise_id,
            vec![2],
        )
        .await?;
    assert_eq!(fiber.await??.into_typed::<Vec<u8>>()?, vec![2]);

    // The new incarnation cannot await the old incarnation's promise either.
    let error = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "await_promise",
            crate::raw_params(vec![old_promise_value]),
        )
        .await
        .expect_err("awaiting the old promise ID must fail");
    assert!(
        format!("{error:?}").contains("not created by the current agent"),
        "unexpected error: {error:?}"
    );

    Ok(())
}

/// Agent deletion and an ordinary completion of one of the deleted incarnation's promises race.
/// The completion is paused between its check that the promise exists and its write of the
/// result. Deletion must not remove the incarnation's promises while that write is outstanding:
/// the write would then land after the removal and leave a row that nothing removes.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn promise_completion_racing_agent_deletion_leaves_no_row_of_the_deleted_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let faults = KeyValueStorageFaults::default();
    let storage: Arc<Mutex<Option<Arc<dyn KeyValueStorage + Send + Sync>>>> = Arc::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                let storage = storage.clone();
                move |inner| {
                    *storage.lock().unwrap() = Some(inner.clone());
                    Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let storage = storage
        .lock()
        .unwrap()
        .clone()
        .expect("the executor uses key-value storage");
    let removal_reached = Arc::new(tokio::sync::Notify::new());
    executor.set_worker_deletion_hook(Arc::new(DurableStateRemovalReached(
        removal_reached.clone(),
    )));

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemHostApi", "promise-completion-racing-delete");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let old_promise_id = promise_id_from_value(
        &executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?,
    );
    let old_namespace = promise_namespace_of(&worker_id, old_promise_id.fingerprint);

    // A completion first checks that the promise exists, then writes its result; both storage
    // calls are labelled `complete`. The first gate lets the check through and arms the second,
    // which holds the write.
    let check = faults.pause_next("complete");
    let mut completion = tokio::spawn({
        let executor = executor.clone();
        let promise_id = old_promise_id.clone();
        async move {
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &promise_id,
                    vec![1],
                )
                .await
        }
        .in_current_span()
    });
    check.entered().await;
    let write = faults.pause_next("complete");
    check.release();
    tokio::select! {
        _ = write.entered() => {}
        result = &mut completion => bail!("the completion did not reach its write: {result:?}"),
    }

    let mut deletion = tokio::spawn({
        let executor = executor.clone();
        let worker_id = worker_id.clone();
        async move { executor.delete_worker(&worker_id).await }.in_current_span()
    });
    removal_reached.notified().await;
    // Deletion now removes the incarnation's durable state, promises included. It must wait for
    // the paused write; the bound only ends the wait for a deletion that must not finish.
    let early_deletion = within(
        DELETION_HOLD_WINDOW,
        "the deletion that must wait for the paused write",
        &mut deletion,
    )
    .await;
    let deletion_finished_during_write = early_deletion.is_ok();
    write.release();
    let completion = completion.await?;
    match early_deletion {
        Ok(deletion) => deletion??,
        Err(_) => deletion.await??,
    }

    assert_eq!(
        storage
            .with("test", "keys")
            .keys(old_namespace.clone())
            .await
            .map_err(|e| anyhow!(e))?,
        Vec::<String>::new(),
        "no promise row of the deleted incarnation may remain"
    );
    assert!(
        !deletion_finished_during_write,
        "deletion finished while a completion was between its check and its write"
    );
    completion?;

    // The re-created agent's promise is untouched by the deleted incarnation's completion.
    executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let new_promise_id = promise_id_from_value(
        &executor
            .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
            .await?
            .into_return_value()
            .ok_or_else(|| anyhow!("expected return value"))?,
    );
    assert_ne!(new_promise_id.fingerprint, old_promise_id.fingerprint);
    assert_eq!(
        storage
            .with("test", "keys")
            .keys(promise_namespace_of(&worker_id, new_promise_id.fingerprint))
            .await
            .map_err(|e| anyhow!(e))?
            .len(),
        1,
        "the re-created agent's promise must be pending and uncompleted"
    );
    assert_eq!(
        storage
            .with("test", "keys")
            .keys(old_namespace)
            .await
            .map_err(|e| anyhow!(e))?,
        Vec::<String>::new()
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn p3_promise_suspend_survives_executor_restart(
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

    let agent_id = agent_key!("GolemHostApi", "p3-promise-restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let promise_id_value = executor
        .invoke_and_await_agent(&component, &agent_id, "create_promise", data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;

    let promise_data = crate::raw_params(vec![promise_id_value.clone()]);
    let await_key = IdempotencyKey::fresh();

    executor
        .invoke_agent_with_key(
            &component,
            &agent_id,
            &await_key,
            "await_promise",
            promise_data.clone(),
        )
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, STATUS_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Suspended, STATUS_TIMEOUT)
        .await?;

    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id_from_value(&promise_id_value),
            vec![42],
        )
        .await?;

    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;

    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &await_key,
            "await_promise",
            promise_data,
        )
        .await?;

    assert_eq!(result.into_typed::<Vec<u8>>()?, vec![42]);

    Ok(())
}

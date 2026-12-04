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

use super::support::DeletionStageHook;
use super::*;
use golem_api_grpc::proto::golem::workerexecutor::v1::CreateWorkerRequest;
use pretty_assertions::assert_eq;
use test_r::test;

#[test]
#[timeout("2m")]
async fn exclusive_create_retries_after_deletion_instead_of_returning_a_missing_agent(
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
    let name = agent_key!("Counter", "create-after-delete");
    let agent = executor.start_agent(&component.id, name.clone()).await?;
    let original = executor.get_worker_metadata(&agent).await?.fingerprint;
    let owned = agent.clone();
    executor.set_worker_deletion_hook(Arc::new(
        DeletionStageHook::observing(owned.clone())
            .failing_once_at(WorkerDeletionStage::CacheRemoved),
    ));
    assert!(executor.delete_worker(&agent).await.is_err());
    assert!(
        executor.worker_is_cached(&owned).await,
        "the failed deletion leaves its generation cached"
    );
    assert!(
        executor.get_worker_metadata_opt(&agent).await?.is_none(),
        "the failed deletion already removed the durable state"
    );

    let key = IdempotencyKey::fresh();
    let request = CreateWorkerRequest {
        constructor: Some(crate::agent::proto_agent_key(&name)?),
        component_id: Some(component.id.into()),
        component_owner_account_id: Some(context.account_id.into()),
        environment_id: Some(context.default_environment_id.into()),
        ignore_already_existing: false,
        auth_ctx: Some(executor.auth_ctx().into()),
        idempotency_key: Some(key.clone().into()),
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let blocked = executor.send_prepare_worker(request.clone()).await?;
    assert!(
        matches!(blocked, Err(WorkerExecutorError::ShardingNotReady)),
        "exclusive acquisition must not return the deleted incarnation: {blocked:?}"
    );

    executor
        .delete_worker_with_fingerprint(&agent, original)
        .await?;
    let success = executor
        .send_prepare_worker(request)
        .await?
        .map_err(|error| anyhow!("exclusive create did not succeed after deletion: {error:?}"))?;
    let returned = success.instance_id.unwrap();
    assert_ne!(
        returned,
        original.0.into(),
        "the create after the deletion makes a new incarnation"
    );
    let metadata = executor.get_worker_metadata(&agent).await?;
    assert_eq!(returned, metadata.fingerprint.0.into());
    Ok(())
}

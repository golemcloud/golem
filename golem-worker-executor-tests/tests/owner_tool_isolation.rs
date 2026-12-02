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
use crate::instance_layer::{
    ToolActivation, owner_component_metadata, run_synchronous_entity_invocation,
};
use golem_common::model::OwnedAgentId;
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentDto;
use golem_common::model::entity::{
    AgentEntity, EntityActivation, ExecutableTarget, FilesystemCapability,
};
use golem_common::model::tool::ToolName;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl};
use golem_worker_executor::durable_host::DurableWorkerCtxView;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestWorkerCtx, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use std::sync::Arc;
use test_r::{inherit_test_dep, test, timeout};
use wasmtime::Store;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[derive(Debug)]
struct StoreObservation {
    owner: OwnedAgentId,
    caller: Caller,
    store_address: usize,
}

/// The owner, the caller and the address of the Store that a tool call runs in.
fn observe(store: &mut Store<TestWorkerCtx>, caller: Caller) -> StoreObservation {
    let owner = store.data().durable_ctx().owned_agent_id().clone();
    let store_address = store as *mut _ as usize;
    StoreObservation {
        owner,
        caller,
        store_address,
    }
}

/// Starts `owner` and calls it, unloads and retires it, and calls it again, so that the agent
/// that answers is reconstructed from its oplog.
async fn reconstruct_owner(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    owner: &ParsedAgentKey,
) -> anyhow::Result<OwnedAgentId> {
    let owner_id = executor.start_agent(&component.id, owner.clone()).await?;
    executor
        .invoke_and_await_agent(component, owner, "healthcheck", data_value!())
        .await?;
    let active = executor
        .active_agent(&owner_id)
        .await
        .expect("owner is active before reconstruction");
    assert_eq!(active.owner_id(), &owner_id);
    let oplog_before_reconstruction = active.execution().oplog().current_oplog_index().await;
    executor.stop_when_idle(&owner_id, GATE_TIMEOUT).await?;
    executor.retire_unloaded_worker(&owner_id).await?;
    assert!(executor.active_agent(&owner_id).await.is_none());

    executor
        .invoke_and_await_agent(component, owner, "healthcheck", data_value!())
        .await?;
    let reconstructed = executor
        .active_agent(&owner_id)
        .await
        .expect("owner is reconstructed");
    assert_eq!(reconstructed.owner_id(), &owner_id);
    assert!(
        reconstructed
            .execution()
            .oplog()
            .current_oplog_index()
            .await
            > oplog_before_reconstruction
    );
    Ok(owner_id)
}

/// The activation of the probe tool `tool_name` of `owner`'s agent type.
fn probe_activation(
    component: &ComponentDto,
    owner: &ParsedAgentKey,
    tool_name: &ToolName,
    account_id: AccountId,
) -> Arc<EntityActivation> {
    Arc::new(
        ToolActivation::new(
            ExecutableTarget::new(component.id, component.revision),
            "test:owner-isolation-probe",
            owner.agent_type.clone(),
            tool_name.clone(),
            account_id,
        )
        .filesystem(FilesystemCapability::Incapable)
        .build(),
    )
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn same_tool_has_fresh_stores_and_owner_isolated_durable_state_after_reconstruction(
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
    let owners = [
        agent_key!("Clock", "tool-owner-a"),
        agent_key!("Clock", "tool-owner-b"),
    ];
    let mut owner_ids = Vec::new();
    for owner in &owners {
        owner_ids.push(reconstruct_owner(&executor, &component, owner).await?);
    }

    let tool_name = ToolName::try_from("owner-isolation-probe").map_err(anyhow::Error::msg)?;
    let entity = AgentEntity::Tool(tool_name.clone());
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut first_calls = Vec::new();

    for (owner, owner_id) in owners.iter().zip(&owner_ids) {
        let active = executor
            .active_agent(owner_id)
            .await
            .expect("owner is active");
        let metadata = owner_component_metadata(&active, component.id, component.revision).await?;
        let activation = probe_activation(&component, owner, &tool_name, context.account_id);
        let barrier = barrier.clone();
        let active = active.clone();
        let owner_id = owner_id.clone();
        let entity = entity.clone();
        first_calls.push(tokio::spawn(async move {
            run_synchronous_entity_invocation(
                &active,
                metadata,
                &owner_id,
                &entity,
                activation,
                move |_, store, caller| {
                    Box::pin(async move {
                        barrier.wait().await;
                        Ok(observe(store, caller))
                    })
                },
            )
            .await
        }));
    }

    let mut observations = Vec::new();
    for call in first_calls {
        observations.push(call.await??);
    }
    observations.sort_by_key(|observation| {
        owner_ids
            .iter()
            .position(|owner_id| *owner_id == observation.owner)
    });
    assert_eq!(observations[0].owner, owner_ids[0]);
    assert_eq!(observations[1].owner, owner_ids[1]);
    assert_eq!(
        observations[0].caller,
        callers::agent(owner_ids[0].agent_id, owners[0].agent_type.clone())
    );
    assert_eq!(
        observations[1].caller,
        callers::agent(owner_ids[1].agent_id, owners[1].agent_type.clone())
    );
    assert_ne!(observations[0].store_address, observations[1].store_address);

    for ((owner, owner_id), first) in owners.iter().zip(&owner_ids).zip(&observations) {
        let active = executor
            .active_agent(owner_id)
            .await
            .expect("reconstructed owner remains active");
        let metadata = owner_component_metadata(&active, component.id, component.revision).await?;
        let activation = probe_activation(&component, owner, &tool_name, context.account_id);
        let second = run_synchronous_entity_invocation(
            &active,
            metadata,
            owner_id,
            &entity,
            activation,
            |_, store, caller| Box::pin(async move { Ok(observe(store, caller)) }),
        )
        .await?;

        assert_eq!(&second.owner, owner_id);
        assert_ne!(second.store_address, first.store_address);
    }

    Ok(())
}

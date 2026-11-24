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

//! Agents with `serial = false`. Exercises the `SharedTally` agent of the shared
//! `agent_sdk_rust` component, whose `&self` methods and background work share one agent value.

use crate::Tracing;
use golem_common::model::PromiseId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::schema::{FromSchema, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, WorkerExecutorTestDependencies, start,
};
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

async fn invoke<T: FromSchema>(
    executor: &(impl TestDsl + Sync),
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    method: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<T> {
    executor
        .invoke_and_await_agent(component, agent, method, params)
        .await?
        .into_typed::<T>()
}

/// The agent type reports `serial = false`. An invocation and the background work spawned by an
/// earlier invocation update the same agent value, and a real restart replays that value with
/// the additions in the order they ran.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_non_serial_agent_shares_its_value_with_its_background_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let serial_of = |type_name: &str| {
        component
            .metadata
            .agent_types
            .iter()
            .find(|agent| agent.declaration.type_name.0 == type_name)
            .map(|agent| agent.declaration.serial)
    };
    assert_eq!(serial_of("SharedTally"), Some(false));
    assert_eq!(serial_of("Tally"), Some(true));

    let agent = agent_key!("SharedTally", context.redis_prefix());
    executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;

    let total: u64 = invoke(
        &executor,
        &component,
        &agent,
        "add_when_released",
        data_value!(Option::<PromiseId>::None, 3u64),
    )
    .await?;
    assert_eq!(total, 3);
    let returned: String = invoke(
        &executor,
        &component,
        &agent,
        "add_in_background",
        data_value!(release.clone(), 4u64),
    )
    .await?;
    assert_eq!(returned, "returned");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let total: u64 = invoke(
        &executor,
        &component,
        &agent,
        "add_when_released",
        data_value!(Option::<PromiseId>::None, 5u64),
    )
    .await?;
    assert_eq!(total, 12);

    drop(executor);
    let executor = start(deps, &context).await?;
    let total: u64 = invoke(&executor, &component, &agent, "total", data_value!()).await?;
    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(total, 12);
    assert_eq!(additions, vec![3, 4, 5]);

    drop(executor);
    Ok(())
}

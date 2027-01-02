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

//! A module that only an agent method imports evaluates in the agent, at the first import. The
//! build runs the component's module-level code, and must not evaluate such a module.

use crate::Tracing;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);

/// Imports the module in the agent, and returns the random ID of its evaluation.
async fn load(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<String> {
    executor
        .invoke_and_await_agent(component, agent_id, "load", data_value!())
        .await?
        .into_typed::<String>()
}

/// The random IDs of all evaluations of the module in the agent.
async fn evaluations(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<Vec<String>> {
    executor
        .invoke_and_await_agent(component, agent_id, "evaluations", data_value!())
        .await?
        .into_typed::<Vec<String>>()
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn dynamically_imported_module_evaluates_once_in_each_agent_at_first_use(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let first = agent_key!("LazyImport", "first");
    let second = agent_key!("LazyImport", "second");

    assert_eq!(
        evaluations(&executor, &component, &first).await?,
        Vec::<String>::new(),
        "the module must not evaluate before its first import"
    );

    let first_id = load(&executor, &component, &first).await?;
    assert_eq!(load(&executor, &component, &first).await?, first_id);
    assert_eq!(
        evaluations(&executor, &component, &first).await?,
        vec![first_id.clone()],
        "a repeated import must not evaluate the module again"
    );

    assert_eq!(
        evaluations(&executor, &component, &second).await?,
        Vec::<String>::new(),
        "an import in one agent must not evaluate the module in another"
    );
    let second_id = load(&executor, &component, &second).await?;
    assert_ne!(second_id, first_id);
    assert_eq!(
        evaluations(&executor, &component, &second).await?,
        vec![second_id]
    );

    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn replay_repeats_the_evaluation_of_a_dynamically_imported_module(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let agent_id = agent_key!("LazyImport", "replayed");
    let id = load(&executor, &component, &agent_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    assert_eq!(load(&executor, &component, &agent_id).await?, id);
    assert_eq!(
        evaluations(&executor, &component, &agent_id).await?,
        vec![id]
    );

    Ok(())
}

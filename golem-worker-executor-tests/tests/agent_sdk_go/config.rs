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

//! Agent config for the Go SDK: values provided at deploy (a flat key and a
//! nested path) are resolved and read back by a configured agent at runtime.

use super::go_agent;
use crate::Tracing;
use golem_common::data_value;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestContext, WorkerExecutorTestDependencies,
    start,
};
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// A configured Go agent reads a flat config value ("greeting") and a nested one
/// ("fee"/"cents") set at deploy time. "cents" is declared as an s64, so its
/// deploy-time value is a canonical base-10 string rather than a JSON number.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_agent_config_read(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_go)
        .with_agent_config(
            "ConfigAgent",
            vec![
                AgentConfigEntryDto {
                    path: vec!["greeting".to_string()],
                    value: serde_json::Value::String("hello".to_string()).into(),
                },
                AgentConfigEntryDto {
                    path: vec!["fee".to_string(), "cents".to_string()],
                    value: serde_json::json!("30").into(),
                },
            ],
        )
        .store()
        .await?;
    let test = ExecutorTest {
        context,
        executor,
        component,
    };
    let configured = go_agent(&test, "ConfigAgent", "go-config-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let greeting = executor
        .invoke_and_await_typed::<String>(&component, &configured.key, "greeting", data_value!())
        .await?;
    assert_eq!(greeting, "hello");

    let cents = executor
        .invoke_and_await_typed::<i64>(&component, &configured.key, "cents", data_value!())
        .await?;
    assert_eq!(cents, 30);

    Ok(())
}

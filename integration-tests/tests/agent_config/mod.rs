// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

mod context;
mod local_agent_config;
mod rpc;
mod shared_agent_config;
mod ts_optional_group_agent_config;

use crate::Tracing;
use context::{RustTestContext, TestContext, TsTestContext};
use golem_test_framework::config::EnvBasedTestDependencies;
use golem_test_framework::dsl::{StoreComponentBuilder, TestDsl};
use integration_tests::registry::config_entry;
use serde_json::json;
use std::sync::Arc;
use test_r::{inherit_test_dep, test_dep};

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

#[test_dep(scope = PerWorker, tagged_as = "ts")]
fn test_context_ts() -> Arc<dyn TestContext> {
    Arc::new(TsTestContext)
}

#[test_dep(scope = PerWorker, tagged_as = "rust")]
fn test_context_rust() -> Arc<dyn TestContext> {
    Arc::new(RustTestContext)
}

/// Completes unrelated agents' deployment config without supplying values for the agents under test.
fn with_required_static_config<'a, Dsl: TestDsl + ?Sized>(
    mut component: StoreComponentBuilder<'a, Dsl>,
    ctx: &Arc<dyn TestContext>,
    excluded: &[&str],
) -> StoreComponentBuilder<'a, Dsl> {
    let mut config_agent = vec![
        config_entry(&["foo"], json!(1)),
        config_entry(&["bar"], json!("fixture")),
        config_entry(&["nested", "a"], json!(true)),
        config_entry(&["nested", "b"], json!([])),
    ];
    let mut configs = vec![
        (
            "LocalConfigAgent",
            ctx.local_config(json!({
                "foo": 1,
                "bar": "fixture",
                "nested": { "a": true, "b": [] },
                "aliasedNested": {}
            })),
        ),
        (
            "RpcLocalConfigAgent",
            vec![config_entry(&["foo"], json!(1))],
        ),
    ];
    if ctx.test_component_file() == "golem_it_agent_sdk_ts" {
        config_agent.push(config_entry(&["aliasedNested"], json!({})));
        configs.extend([
            (
                "NativeConfigAgent",
                vec![
                    config_entry(&["maxChars"], json!(32)),
                    config_entry(&["displayRecord"], json!({ "displayName": "fixture" })),
                ],
            ),
            (
                "OptionalGroupConfigAgent",
                vec![config_entry(&["required"], json!("deployment"))],
            ),
        ]);
    } else {
        config_agent.push(config_entry(&["aliased_nested", "c"], json!(null)));
        configs.push((
            "SnapshotLoadProbe",
            vec![config_entry(&["marker"], json!("fixture"))],
        ));
    }
    configs.push(("ConfigAgent", config_agent));
    for (agent_type, config) in configs {
        if !excluded.contains(&agent_type) {
            component = component.with_agent_config(agent_type, config);
        }
    }
    component
}

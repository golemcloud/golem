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

use super::{StoreComponentBuilder, TestDsl};
use golem_common::model::agent::AgentConfigEntryDto;
use serde_json::{Value, json};

fn config_entry(path: &[&str], value: Value) -> AgentConfigEntryDto {
    AgentConfigEntryDto {
        path: path.iter().map(|segment| (*segment).to_string()).collect(),
        value: value.into(),
    }
}

impl<Dsl: TestDsl + ?Sized> StoreComponentBuilder<'_, Dsl> {
    /// Completes known test fixtures for deployment. Excluded agents receive no fills.
    /// Call `with_agent_config` afterward to replace an agent's fixture configuration.
    pub fn with_required_static_config(mut self, excluded: &[&str]) -> Self {
        let configs = match self.wasm_name.as_str() {
            "it_agent_counters_release" | "it_agent_counters_v2_release" => vec![(
                "PackageFileAgent",
                vec![
                    config_entry(&["file"], json!("fixture")),
                    config_entry(&["text"], json!("fixture")),
                ],
            )],
            "golem_it_host_api_tests_release" => vec![(
                "WasiConfig",
                vec![
                    config_entry(&["k1"], json!("v1")),
                    config_entry(&["k2"], json!("v2")),
                ],
            )],
            "golem_it_agent_rpc_rust_release" => vec![(
                "ConfiguredRpcTarget",
                vec![
                    config_entry(&["label"], json!("fixture")),
                    config_entry(&["count"], json!(0)),
                ],
            )],
            "it_agent_update_v1_release" | "it_agent_update_v2_release" => vec![(
                "CounterAgent",
                vec![config_entry(&["var1"], json!("value1"))],
            )],
            "golem_it_tool_streaming_rust_caller_release" => vec![(
                "EnvironmentProbeCaller",
                vec![config_entry(&["marker"], json!("fixture"))],
            )],
            "golem_it_agent_sdk_rust_release" | "golem_it_agent_sdk_ts" => {
                let ts = self.wasm_name == "golem_it_agent_sdk_ts";
                let mut config_agent = vec![
                    config_entry(&["foo"], json!(1)),
                    config_entry(&["bar"], json!("fixture")),
                    config_entry(&["nested", "a"], json!(true)),
                    config_entry(&["nested", "b"], json!([])),
                ];
                config_agent.push(if ts {
                    config_entry(&["aliasedNested"], json!({}))
                } else {
                    config_entry(&["aliasedNested", "c"], json!(null))
                });
                let local_config = if ts {
                    vec![
                        config_entry(&["foo"], json!(1)),
                        config_entry(&["bar"], json!("fixture")),
                        config_entry(&["nested"], json!({ "a": true, "b": [] })),
                        config_entry(&["aliasedNested"], json!({})),
                    ]
                } else {
                    config_agent.clone()
                };
                let mut configs = vec![
                    ("ConfigAgent", config_agent),
                    ("LocalConfigAgent", local_config),
                    (
                        "RpcLocalConfigAgent",
                        vec![config_entry(&["foo"], json!(1))],
                    ),
                ];
                if ts {
                    configs.extend([
                        (
                            "NativeConfigAgent",
                            vec![
                                config_entry(&["maxChars"], json!(32)),
                                config_entry(
                                    &["displayRecord"],
                                    json!({ "displayName": "fixture" }),
                                ),
                            ],
                        ),
                        (
                            "OptionalGroupConfigAgent",
                            vec![config_entry(&["required"], json!("deployment"))],
                        ),
                    ]);
                } else {
                    configs.extend([
                        (
                            "SnapshotLoadProbe",
                            vec![config_entry(&["marker"], json!("fixture"))],
                        ),
                        (
                            "StaticRequiredAgent",
                            vec![config_entry(&["required"], json!("deployment"))],
                        ),
                        (
                            "StaticProjectedAgent",
                            vec![config_entry(&["connectionGroup", "http2Port"], json!(23))],
                        ),
                    ]);
                }
                configs
            }
            _ => Vec::new(),
        };
        for (agent_type, config) in configs {
            self = self.with_agent_config(
                agent_type,
                if excluded.contains(&agent_type) {
                    Vec::new()
                } else {
                    config
                },
            );
        }
        self
    }
}

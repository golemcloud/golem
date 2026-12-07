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

//! The per-language test component and method names of the agent config tests, and the calls
//! that the tests share.

use anyhow::{anyhow, bail};
use convert_case::ccase;
use golem_common::data_value;
use golem_common::model::agent::{AgentConfigEntryDto, ParsedAgentKey};
use golem_common::model::agent_secret::AgentSecretPath;
use golem_common::model::component::ComponentDto;
use golem_common::model::deployment::DeploymentAgentSecretDefault;
use golem_common::schema::SchemaValue;
use golem_test_framework::dsl::TestDsl;
use serde_json::json;
use std::sync::Arc;

pub trait TestContext: std::fmt::Debug + Send + Sync {
    fn test_component_file(&self) -> &'static str;
    fn test_component_name(&self) -> &'static str;
    fn agent_method_name(&self) -> &'static str;
    // Only the `agent_config_live_mutation` binary calls the replay gate methods; the
    // `integration` binary includes this module too.
    #[allow(dead_code)]
    fn create_replay_gate_method_name(&self) -> &'static str;
    #[allow(dead_code)]
    fn reveal_secret_then_await_replay_gate_method_name(&self) -> &'static str;
    #[allow(dead_code)]
    fn reveal_held_secret_across_replay_gates_method_name(&self) -> &'static str;
    fn case_config_path_segment(&self, segment: &str) -> String;
    // Only the `integration` binary supplies creation overrides through this method.
    #[allow(dead_code)]
    fn local_config(&self, value: serde_json::Value) -> Vec<AgentConfigEntryDto>;
}

#[derive(Debug)]
pub struct TsTestContext;

impl TestContext for TsTestContext {
    fn test_component_file(&self) -> &'static str {
        "golem_it_agent_sdk_ts"
    }
    fn test_component_name(&self) -> &'static str {
        "golem-it:agent-sdk-ts"
    }
    fn agent_method_name(&self) -> &'static str {
        "echoLocalConfig"
    }
    fn create_replay_gate_method_name(&self) -> &'static str {
        "createReplayGate"
    }
    fn reveal_secret_then_await_replay_gate_method_name(&self) -> &'static str {
        "revealSecretThenAwaitReplayGate"
    }
    fn reveal_held_secret_across_replay_gates_method_name(&self) -> &'static str {
        "revealHeldSecretAcrossReplayGates"
    }
    fn case_config_path_segment(&self, segment: &str) -> String {
        ccase!(kebab -> camel, segment)
    }

    fn local_config(&self, value: serde_json::Value) -> Vec<AgentConfigEntryDto> {
        value
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| AgentConfigEntryDto {
                path: vec![name.clone()],
                value: value.clone().into(),
            })
            .collect()
    }
}

#[derive(Debug)]
pub struct RustTestContext;

impl TestContext for RustTestContext {
    fn test_component_file(&self) -> &'static str {
        "golem_it_agent_sdk_rust_release"
    }
    fn test_component_name(&self) -> &'static str {
        "golem-it:agent-sdk-rust"
    }
    fn agent_method_name(&self) -> &'static str {
        "echo_local_config"
    }
    fn create_replay_gate_method_name(&self) -> &'static str {
        "create_replay_gate"
    }
    fn reveal_secret_then_await_replay_gate_method_name(&self) -> &'static str {
        "reveal_secret_then_await_replay_gate"
    }
    fn reveal_held_secret_across_replay_gates_method_name(&self) -> &'static str {
        "reveal_held_secret_across_replay_gates"
    }
    fn case_config_path_segment(&self, segment: &str) -> String {
        ccase!(kebab -> camel, segment)
    }

    fn local_config(&self, value: serde_json::Value) -> Vec<AgentConfigEntryDto> {
        value
            .as_object()
            .unwrap()
            .iter()
            .flat_map(|(name, value)| match value.as_object() {
                Some(fields) => fields
                    .iter()
                    .map(|(field, value)| AgentConfigEntryDto {
                        path: vec![name.clone(), field.clone()],
                        value: value.clone().into(),
                    })
                    .collect(),
                None => vec![AgentConfigEntryDto {
                    path: vec![name.clone()],
                    value: value.clone().into(),
                }],
            })
            .collect()
    }
}

/// Invokes the config echo method of `agent` and parses the JSON string that it returns.
pub async fn echoed_config(
    user: &(impl TestDsl + Sync),
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    ctx: &Arc<dyn TestContext>,
) -> anyhow::Result<serde_json::Value> {
    let response = user
        .invoke_and_await_agent(component, agent, ctx.agent_method_name(), data_value!())
        .await?
        .into_return_value()
        .ok_or_else(|| anyhow!("expected return value"))?;
    let SchemaValue::String(config) = response else {
        bail!("expected the echoed config as a string, got {response:?}");
    };
    Ok(serde_json::from_str(&config)?)
}

/// The deployment defaults of the `SharedConfigAgent` secrets: `secret` with the value `secret`,
/// and `complex-secret` with `{"foo": "foo", "bar": 1}`.
pub fn default_secrets(
    ctx: &Arc<dyn TestContext>,
    secret: serde_json::Value,
) -> Vec<DeploymentAgentSecretDefault> {
    vec![
        DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec!["secret".into()]),
            secret_value: secret,
        },
        DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec![ctx.case_config_path_segment("complex-secret")]),
            secret_value: json!({
                "foo": "foo",
                "bar": 1,
            }),
        },
        DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec![
                "nested".into(),
                ctx.case_config_path_segment("nested-secret"),
            ]),
            secret_value: json!(42),
        },
        DeploymentAgentSecretDefault {
            path: AgentSecretPath(vec![ctx.case_config_path_segment("secret-path")]),
            secret_value: json!("fixture"),
        },
    ]
}

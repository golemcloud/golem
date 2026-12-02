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

//! The per-language test component and method names of the agent config tests.

use convert_case::ccase;

pub trait TestContext: std::fmt::Debug + Send + Sync {
    fn test_component_file(&self) -> &'static str;
    fn test_component_name(&self) -> &'static str;
    fn agent_method_name(&self) -> &'static str;
    fn create_replay_gate_method_name(&self) -> &'static str;
    fn reveal_secret_then_await_replay_gate_method_name(&self) -> &'static str;
    fn reveal_held_secret_across_replay_gates_method_name(&self) -> &'static str;
    fn case_config_path_segment(&self, segment: &str) -> String;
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
        ccase!(kebab -> snake, segment)
    }
}

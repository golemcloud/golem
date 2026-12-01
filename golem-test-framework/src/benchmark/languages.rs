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

#[derive(Debug, Clone, Copy)]
pub struct BenchmarkLanguage {
    pub fixture: &'static str,
    pub component: &'static str,
    pub agent_type: &'static str,
    pub rpc_agent_type: &'static str,
    pub series_prefix: &'static str,
    pub http_path_prefix: &'static str,
    pub large_input_method: &'static str,
    pub cpu_intensive_method: &'static str,
}

impl BenchmarkLanguage {
    pub fn method_name<'a>(&self, method: &'a str) -> &'a str {
        match method {
            "large_input" => self.large_input_method,
            "cpu_intensive" => self.cpu_intensive_method,
            _ => method,
        }
    }
}

pub const RUST: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_rust_release",
    component: "benchmark:agent-rust",
    agent_type: "RustBenchmarkAgent",
    rpc_agent_type: "RustRpcBenchmarkAgent",
    series_prefix: "rust-agent-",
    http_path_prefix: "/rust",
    large_input_method: "large_input",
    cpu_intensive_method: "cpu_intensive",
};

pub const TYPESCRIPT: BenchmarkLanguage = BenchmarkLanguage {
    fixture: "benchmark_agent_ts",
    component: "benchmark:agent-ts",
    agent_type: "BenchmarkAgent",
    rpc_agent_type: "RpcBenchmarkAgent",
    series_prefix: "ts-agent-",
    http_path_prefix: "",
    large_input_method: "largeInput",
    cpu_intensive_method: "cpuIntensive",
};

pub const BENCHMARK_LANGUAGES: &[BenchmarkLanguage] = &[RUST, TYPESCRIPT];

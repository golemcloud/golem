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

#[cfg(test)]
test_r::enable!();

pub mod agent;
pub mod extraction;
#[cfg(feature = "javascript")]
pub mod javascript;
#[cfg(test)]
mod oplog_tests;
mod retry_policy;
#[cfg(test)]
mod tool_tests;
#[cfg(test)]
mod wit_tests;

/// `wasmtime`-generated bindings for the shared `golem:agent/common@2.0.0`
/// interface (the schema-based agent model) and the `golem:api/retry@1.5.0`
/// retry-policy types. The worker-executor's `preview2` bindgen remaps
/// `golem:agent/common@2.0.0` onto these types so the host and discovery
/// share one definition. This is the single agent bindgen in the workspace.
pub mod bindings {
    wasmtime::component::bindgen!({
          path: "wit",
          world: "golem-component-host",
          imports: {
            default: async | trappable,
          },
          exports: { default: async },
          require_store_data_send: true,
          anyhow: true,
          with: {
            "golem:core/types@2.0.0": golem_schema::schema::wit::wire,
            "golem:core/http@2.0.0": golem_schema::http::wit::wire,
            "golem:tool/common@0.1.0": golem_schema::schema::tool::wit::wire,
          },
          wasmtime_crate: ::wasmtime
    });
}

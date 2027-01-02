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

mod account;
mod account_usage;
mod agent_identity;
mod agent_secret;
mod application;
mod audit;
mod auth;
mod component;
mod denials;
mod deployment;
mod domain_registration;
mod environment;
mod environment_plugin_grants;
mod http_api_deployment;
mod oplog_entry;
mod permission_share;
mod plugin_registration;
mod reports;
mod resource_definition;
mod retry_policies;
mod revision_reads;
mod rpc_auth;
mod security_schemes;
pub(crate) mod streaming_rpc;
pub(crate) mod tool_env_overlay;
mod tool_invocation_pins;

use golem_test_framework::config::EnvBasedTestDependencies;
use test_r::inherit_test_dep;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);

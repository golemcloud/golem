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

// Repos
pub mod account;
pub mod account_guard;
pub mod account_resource_override;
pub mod account_tree;
pub mod account_usage;
pub mod agent_secret;
pub mod application;
pub mod audit_staging;
pub mod card;
pub mod card_store;
pub mod card_token;
pub mod component;
pub mod deployment;
pub mod domain_registration;
pub mod environment;
pub mod environment_plugin_grant;
pub mod environment_tool_grant;
pub mod environment_tool_middleware_grant;
pub mod http_api_deployment;
pub mod installation;
pub mod limit;
pub mod managed_value;
pub mod mcp_deployment;
pub mod mcp_oauth;
pub mod oauth2_token;
pub mod oauth2_webflow_state;
pub mod package;
pub mod permission_share;
pub mod plan;
pub mod plan_storage;
pub mod plugin;
pub mod registry_change;
pub(crate) mod release_grant_lifecycle;
pub mod report;
pub mod resource_definition;
pub mod retry_policy;
pub mod security_scheme;
pub mod shared_config;
pub mod token;
pub mod tool_middleware_release;
pub mod tool_release;
pub mod volume;

pub(crate) const REGISTRY_CHANGE_ADVISORY_LOCK_KEY: i64 = 100;

// Model for SQL records and fields
pub mod model;

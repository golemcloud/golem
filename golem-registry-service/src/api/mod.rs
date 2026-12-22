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

pub mod account_tokens;
pub mod account_usage;
pub mod accounts;
pub mod admin;
pub mod agent_secrets;
pub mod applications;
pub mod cards;
pub mod components;
#[cfg(test)]
mod deployment_publication_tests;
pub mod domain_registrations;
pub mod environment_plugin_grants;
pub mod environment_tool_grants;
pub mod environment_tool_middleware_grants;
pub mod environments;
pub mod error;
pub mod http_api_deployments;
pub mod login;
pub mod mcp_deployments;
pub mod mcp_import_oauth;
pub mod mcp_imports;
pub mod me;
pub mod permission_shares;
pub mod plugin_registrations;
pub mod reports;
pub mod resource_definitions;
pub mod retry_policies;
pub mod security_schemes;
pub mod shared_configs;
pub mod tokens;
pub mod tool_middleware_releases;
pub mod tool_releases;

use self::account_usage::AccountUsageApi;
use self::accounts::AccountsApi;
use self::admin::AdminApi;
use self::agent_secrets::AgentSecretsApi;
use self::applications::ApplicationsApi;
use self::cards::CardsApi;
use self::components::ComponentsApi;
use self::domain_registrations::DomainRegistrationsApi;
use self::environment_plugin_grants::EnvironmentPluginGrantsApi;
use self::environment_tool_grants::EnvironmentToolGrantsApi;
use self::environment_tool_middleware_grants::EnvironmentToolMiddlewareGrantsApi;
use self::environments::EnvironmentsApi;
use self::error::ApiError;
use self::http_api_deployments::HttpApiDeploymentsApi;
use self::login::LoginApi;
use self::mcp_deployments::McpDeploymentsApi;
use self::mcp_import_oauth::McpImportOAuthApi;
use self::mcp_imports::McpImportsApi;
use self::me::MeApi;
use self::permission_shares::PermissionSharesApi;
use self::plugin_registrations::PluginRegistrationsApi;
use self::reports::ReportsApi;
use self::resource_definitions::ResourceDefinitionsApi;
use self::retry_policies::RetryPoliciesApi;
mod volumes;
use self::security_schemes::SecuritySchemesApi;
use self::shared_configs::SharedConfigsApi;
use self::tokens::TokensApi;
use self::tool_middleware_releases::ToolMiddlewareReleasesApi;
use self::tool_releases::ToolReleasesApi;
use self::volumes::VolumesApi;
use crate::bootstrap::Services;
use golem_service_base::api::HealthcheckApi;
use poem_openapi::OpenApiService;

pub type Apis = (
    HealthcheckApi,
    AccountsApi,
    AccountUsageApi,
    AgentSecretsApi,
    ApplicationsApi,
    CardsApi,
    ComponentsApi,
    DomainRegistrationsApi,
    (
        AdminApi,
        EnvironmentPluginGrantsApi,
        EnvironmentToolGrantsApi,
        EnvironmentToolMiddlewareGrantsApi,
        EnvironmentsApi,
    ),
    HttpApiDeploymentsApi,
    (LoginApi, MeApi),
    (
        (McpDeploymentsApi, McpImportOAuthApi, McpImportsApi),
        PermissionSharesApi,
        PluginRegistrationsApi,
    ),
    (ReportsApi, ResourceDefinitionsApi),
    (RetryPoliciesApi, VolumesApi),
    (SecuritySchemesApi, SharedConfigsApi),
    (TokensApi, ToolReleasesApi, ToolMiddlewareReleasesApi),
);

pub fn make_open_api_service(services: &Services) -> OpenApiService<Apis, ()> {
    OpenApiService::new(
        (
            HealthcheckApi::new(services.golem_issuer.clone()),
            AccountsApi::new(
                services.account_service.clone(),
                services.token_service.clone(),
                services.auth_service.clone(),
            ),
            AccountUsageApi::new(
                services.account_usage_service.clone(),
                services.account_resource_override_service.clone(),
                services.auth_service.clone(),
            ),
            AgentSecretsApi::new(
                services.agent_secret_service.clone(),
                services.auth_service.clone(),
            ),
            ApplicationsApi::new(
                services.application_service.clone(),
                services.auth_service.clone(),
            ),
            CardsApi::new(services.card_service.clone(), services.auth_service.clone()),
            ComponentsApi::new(
                services.component_service.clone(),
                services.component_write_service.clone(),
                services.auth_service.clone(),
            ),
            DomainRegistrationsApi::new(
                services.domain_registration_service.clone(),
                services.auth_service.clone(),
            ),
            (
                AdminApi::new(
                    services.token_service.clone(),
                    services.auth_service.clone(),
                ),
                EnvironmentPluginGrantsApi::new(
                    services.environment_plugin_grant_service.clone(),
                    services.auth_service.clone(),
                ),
                EnvironmentToolGrantsApi::new(
                    services.environment_tool_grant_service.clone(),
                    services.auth_service.clone(),
                ),
                EnvironmentToolMiddlewareGrantsApi::new(
                    services.environment_tool_middleware_grant_service.clone(),
                    services.auth_service.clone(),
                ),
                EnvironmentsApi::new(
                    services.environment_service.clone(),
                    services.deployment_service.clone(),
                    services.deployment_write_service.clone(),
                    services.component_write_service.clone(),
                    services.auth_service.clone(),
                ),
            ),
            HttpApiDeploymentsApi::new(
                services.http_api_deployment_service.clone(),
                services.auth_service.clone(),
            ),
            (
                LoginApi::new(services.login_system.clone()),
                MeApi::new(
                    services.token_service.clone(),
                    services.environment_service.clone(),
                    services.auth_service.clone(),
                ),
            ),
            (
                (
                    McpDeploymentsApi::new(
                        services.mcp_deployment_service.clone(),
                        services.auth_service.clone(),
                    ),
                    McpImportOAuthApi::new(
                        services.mcp_oauth_service.clone(),
                        services.auth_service.clone(),
                    ),
                    McpImportsApi::new(
                        services.mcp_import_resolver.clone(),
                        services.auth_service.clone(),
                    ),
                ),
                PermissionSharesApi::new(
                    services.permission_share_service.clone(),
                    services.auth_service.clone(),
                ),
                PluginRegistrationsApi::new(
                    services.plugin_registration_service.clone(),
                    services.auth_service.clone(),
                ),
            ),
            (
                ReportsApi::new(
                    services.reports_service.clone(),
                    services.auth_service.clone(),
                ),
                ResourceDefinitionsApi::new(
                    services.resource_definition_service.clone(),
                    services.auth_service.clone(),
                ),
            ),
            (
                RetryPoliciesApi::new(
                    services.retry_policy_service.clone(),
                    services.auth_service.clone(),
                ),
                VolumesApi::new(
                    services.volume_service.clone(),
                    services.auth_service.clone(),
                ),
            ),
            (
                SecuritySchemesApi::new(
                    services.security_scheme_service.clone(),
                    services.auth_service.clone(),
                ),
                SharedConfigsApi::new(
                    services.shared_config_service.clone(),
                    services.auth_service.clone(),
                ),
            ),
            (
                TokensApi::new(
                    services.token_service.clone(),
                    services.auth_service.clone(),
                ),
                ToolReleasesApi::new(
                    services.tool_release_service.clone(),
                    services.auth_service.clone(),
                ),
                ToolMiddlewareReleasesApi::new(
                    services.tool_middleware_release_service.clone(),
                    services.auth_service.clone(),
                ),
            ),
        ),
        "Golem API",
        "1.0",
    )
}

pub type ApiResult<T> = Result<T, ApiError>;

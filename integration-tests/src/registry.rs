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

use golem_client::api::{
    RegistryServiceClient, RegistryServiceClientLive, RegistryServiceDeployEnvironmentError,
};
use golem_common::model::agent::{AgentConfigEntryDto, AgentTypeName};
use golem_common::model::application::Application;
use golem_common::model::base64::Base64;
use golem_common::model::component::{ComponentDto, ConfigBindingDto};
use golem_common::model::deployment::{CurrentDeployment, DeploymentCreation, DeploymentPlan};
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentUpdate};
use golem_common::model::environment_plugin_grant::{
    EnvironmentPluginGrant, EnvironmentPluginGrantCreation,
};
use golem_common::model::http_api_deployment::{
    HttpApiDeploymentAgentOptions, HttpApiDeploymentCreation,
};
use golem_common::model::permission_share::{
    PermissionShare, PermissionShareCreation, PermissionShareData, PermissionShareName,
};
use golem_common::model::plugin_registration::{
    OplogProcessorPluginSpec, PluginRegistrationCreation, PluginRegistrationDto, PluginSpecDto,
};
use golem_service_base::clients::registry::{GrpcRegistryService, GrpcRegistryServiceConfig};
use golem_service_base::grpc::client::GrpcClientConfig;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, environment_update};
use std::collections::BTreeMap;

/// A user, its registry client, and a new environment, with auto-deploy on.
pub struct RegistryEnv {
    pub user: TestUserContext<EnvBasedTestDependencies>,
    pub client: RegistryServiceClientLive,
    pub env: Environment,
}

impl RegistryEnv {
    pub async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let (_, env) = user.app_and_env().await?;
        let client = deps.registry_service().client(&user.token).await;
        Ok(Self { user, client, env })
    }
}

/// A user with auto-deploy off, its registry client, and a new application and environment.
pub struct ManualDeployEnv {
    pub user: TestUserContext<EnvBasedTestDependencies>,
    pub client: RegistryServiceClientLive,
    pub app: Application,
    pub env: Environment,
}

impl ManualDeployEnv {
    pub async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?.with_auto_deploy(false);
        let client = deps.registry_service().client(&user.token).await;
        let (app, env) = user.app_and_env().await?;
        Ok(Self {
            user,
            client,
            app,
            env,
        })
    }

    /// Updates the environment's compatibility check and keeps the updated environment.
    pub async fn set_compatibility_check(&mut self, enabled: bool) -> anyhow::Result<()> {
        self.env = self
            .client
            .update_environment(
                &self.env.id.0,
                &EnvironmentUpdate {
                    compatibility_check: Some(enabled),
                    ..environment_update(&self.env)
                },
            )
            .await?;
        Ok(())
    }

    pub async fn plan(&self) -> anyhow::Result<DeploymentPlan> {
        Ok(self
            .client
            .get_environment_deployment_plan(&self.env.id.0)
            .await?)
    }

    pub async fn deploy(
        &self,
        deployment: &DeploymentCreation,
    ) -> Result<CurrentDeployment, golem_client::Error<RegistryServiceDeployEnvironmentError>> {
        self.client
            .deploy_environment(&self.env.id.0, deployment)
            .await
    }
}

/// An oplog-processor plugin registered on the `oplog_processor_release` test component, and its
/// grant in an environment.
pub struct OplogProcessorPlugin {
    pub component: ComponentDto,
    pub plugin: PluginRegistrationDto,
    pub grant: EnvironmentPluginGrant,
}

impl OplogProcessorPlugin {
    /// Stores the processor component in `env`, registers it as the plugin `name` of `user`'s
    /// account, and grants the plugin to `env`.
    pub async fn register(
        user: &TestUserContext<EnvBasedTestDependencies>,
        env: &EnvironmentId,
        name: &str,
    ) -> anyhow::Result<Self> {
        let component = user
            .component(env, "oplog_processor_release")
            .store()
            .await?;
        Self::register_component(user, env, component, name).await
    }

    /// Registers this plugin's processor component a second time, as the plugin `name`, and
    /// grants it to `env`.
    pub async fn register_another(
        &self,
        user: &TestUserContext<EnvBasedTestDependencies>,
        env: &EnvironmentId,
        name: &str,
    ) -> anyhow::Result<Self> {
        Self::register_component(user, env, self.component.clone(), name).await
    }

    /// Registers `component` as the oplog-processor plugin `name` of `user`'s account, and
    /// grants the plugin to `env`.
    pub async fn register_component(
        user: &TestUserContext<EnvBasedTestDependencies>,
        env: &EnvironmentId,
        component: ComponentDto,
        name: &str,
    ) -> anyhow::Result<Self> {
        let client = user.registry_service_client().await;
        let plugin = client
            .create_plugin(
                &user.account_id.0,
                &PluginRegistrationCreation {
                    name: name.to_string(),
                    version: "v1".to_string(),
                    description: "A test".to_string(),
                    icon: Base64(Vec::new()),
                    homepage: "none".to_string(),
                    spec: PluginSpecDto::OplogProcessor(OplogProcessorPluginSpec {
                        component_id: component.id,
                        component_revision: component.revision,
                    }),
                },
            )
            .await?;
        let grant = client
            .create_environment_plugin_grant(
                &env.0,
                &EnvironmentPluginGrantCreation {
                    plugin_registration_id: plugin.id,
                },
            )
            .await?;
        Ok(Self {
            component,
            plugin,
            grant,
        })
    }
}

/// The path `{owner email}/{application}/{environment}` that permission patterns use for `env`.
pub fn env_path(owner: &TestUserContext<EnvBasedTestDependencies>, env: &Environment) -> String {
    format!(
        "{}/{}/{}",
        owner.account_email.as_str(),
        env.application_name.0,
        env.name.0
    )
}

/// Shares the permission patterns `lower_positive` of `owner`'s account with `grantee`, as the
/// share `name`.
pub async fn share_permissions(
    owner: &TestUserContext<EnvBasedTestDependencies>,
    grantee: &TestUserContext<EnvBasedTestDependencies>,
    name: &str,
    lower_positive: Vec<String>,
) -> anyhow::Result<PermissionShare> {
    Ok(owner
        .registry_service_client()
        .await
        .create_permission_share(
            &owner.account_id.0,
            &PermissionShareCreation {
                target_account_email: grantee.account_email.clone(),
                name: PermissionShareName(name.to_string()),
                data: PermissionShareData {
                    lower_positive,
                    lower_negative: Vec::new(),
                    upper_positive: Vec::new(),
                    upper_negative: Vec::new(),
                },
            },
        )
        .await?)
}

/// A gRPC client of the registry service of `deps`.
pub fn grpc_registry(deps: &EnvBasedTestDependencies) -> GrpcRegistryService {
    let registry_service = deps.registry_service();
    GrpcRegistryService::new(&GrpcRegistryServiceConfig {
        host: registry_service.grpc_host(),
        port: registry_service.grpc_port(),
        client_config: GrpcClientConfig::default(),
        invalidation_event_subscriber: Default::default(),
    })
}

/// The agent config entry `value` at `path`.
pub fn config_entry(path: &[&str], value: serde_json::Value) -> AgentConfigEntryDto {
    AgentConfigEntryDto {
        path: path.iter().map(|segment| segment.to_string()).collect(),
        value: value.into(),
    }
}

/// The provisioned config binding `value` at `path`.
pub fn config_binding(path: &[&str], value: serde_json::Value) -> ConfigBindingDto {
    ConfigBindingDto {
        path: path.iter().map(|segment| segment.to_string()).collect(),
        value: value.into(),
        origins: None,
    }
}

/// An HTTP API deployment of the agent types `agents` on `domain`, with the default options.
pub fn http_api_deployment_creation(domain: Domain, agents: &[&str]) -> HttpApiDeploymentCreation {
    HttpApiDeploymentCreation {
        tools: BTreeMap::new(),
        scheme: Default::default(),
        domain,
        agents: agents
            .iter()
            .map(|agent| {
                (
                    AgentTypeName(agent.to_string()),
                    HttpApiDeploymentAgentOptions::default(),
                )
            })
            .collect::<BTreeMap<_, _>>(),
        webhooks_prefix: HttpApiDeploymentCreation::default_webhooks_prefix(),
        openapi_endpoint_prefix: HttpApiDeploymentCreation::default_openapi_endpoint_prefix(),
    }
}

/// Registers a new domain in `env`, creates an HTTP API deployment of the agent type `agent` on
/// it, and deploys `env`. Returns the domain.
pub async fn deploy_http_agent(
    user: &TestUserContext<EnvBasedTestDependencies>,
    env: &EnvironmentId,
    agent: &str,
) -> anyhow::Result<Domain> {
    let domain = user.register_domain(env).await?;
    user.registry_service_client()
        .await
        .create_http_api_deployment(
            &env.0,
            &http_api_deployment_creation(domain.clone(), &[agent]),
        )
        .await?;
    user.deploy_environment(*env).await?;
    Ok(domain)
}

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
use golem_common::model::base64::Base64;
use golem_common::model::component::ComponentDto;
use golem_common::model::deployment::{CurrentDeployment, DeploymentCreation, DeploymentPlan};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentUpdate};
use golem_common::model::environment_plugin_grant::{
    EnvironmentPluginGrant, EnvironmentPluginGrantCreation,
};
use golem_common::model::permission_share::{
    PermissionShare, PermissionShareCreation, PermissionShareData, PermissionShareName,
};
use golem_common::model::plugin_registration::{
    OplogProcessorPluginSpec, PluginRegistrationCreation, PluginRegistrationDto, PluginSpecDto,
};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, environment_update};

/// A user with auto-deploy off, its registry client, and a new environment.
pub struct ManualDeployEnv {
    pub user: TestUserContext<EnvBasedTestDependencies>,
    pub client: RegistryServiceClientLive,
    pub env: Environment,
}

impl ManualDeployEnv {
    pub async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?.with_auto_deploy(false);
        let client = deps.registry_service().client(&user.token).await;
        let (_, env) = user.app_and_env().await?;
        Ok(Self { user, client, env })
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

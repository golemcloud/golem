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
use golem_common::model::deployment::{CurrentDeployment, DeploymentCreation, DeploymentPlan};
use golem_common::model::environment::{Environment, EnvironmentUpdate};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDslExtended, environment_update};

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

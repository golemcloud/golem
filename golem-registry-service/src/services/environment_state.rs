// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::agent_secret::{AgentSecretError, AgentSecretService};
use super::deployment::{DeploymentError, DeploymentService};
use super::oauth_secret::{OAuthSecretError, OAuthSecretService};
use super::retry_policy::{RetryPolicyError, RetryPolicyService};
use golem_common::model::agent_secret::{
    AgentSecretId, AgentSecretOwner, AgentSecretReadMode, AgentSecretRevision,
    AgentSecretRevisionSelector, CanonicalAgentSecretPath,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::AgentDeploymentDetails;
use golem_service_base::model::agent_secret::AgentSecret;
use golem_service_base::model::environment::EnvironmentState;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum EnvironmentStateError {
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for EnvironmentStateError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    EnvironmentStateError,
    DeploymentError,
    AgentSecretError,
    OAuthSecretError,
    RetryPolicyError
);

pub struct EnvironmentStateService {
    pub deployment_service: Arc<DeploymentService>,
    pub agent_secret_service: Arc<AgentSecretService>,
    pub oauth_secret_service: Arc<OAuthSecretService>,
    pub retry_policy_service: Arc<RetryPolicyService>,
}

impl EnvironmentStateService {
    pub fn new(
        deployment_service: Arc<DeploymentService>,
        agent_secret_service: Arc<AgentSecretService>,
        oauth_secret_service: Arc<OAuthSecretService>,
        retry_policy_service: Arc<RetryPolicyService>,
    ) -> Self {
        Self {
            deployment_service,
            agent_secret_service,
            oauth_secret_service,
            retry_policy_service,
        }
    }

    pub async fn get_environment_state(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<EnvironmentState, EnvironmentStateError> {
        let deployed_agent_types = self
            .deployment_service
            .list_deployed_agent_types(environment_id)
            .await?;

        let agent_deployment_details = deployed_agent_types
            .into_iter()
            .map(|at| {
                (
                    at.agent_type.type_name.clone(),
                    AgentDeploymentDetails::from(at),
                )
            })
            .collect();

        let agent_secrets = self
            .agent_secret_service
            .list_in_environment_unchecked(environment_id)
            .await?
            .into_iter()
            .map(|sec| (sec.path.clone(), sec))
            .collect();

        let retry_policies =
            self.retry_policy_service
                .list_in_environment_unchecked(environment_id)
                .await?
                .into_iter()
                .filter_map(|stored| {
                    match golem_common::model::retry_policy::NamedRetryPolicy::try_from(stored) {
                        Ok(p) => Some(p),
                        Err(e) => {
                            tracing::warn!(
                                "Skipping invalid retry policy in environment {environment_id}: {e}"
                            );
                            None
                        }
                    }
                })
                .collect();

        let tool_deployment = self
            .deployment_service
            .get_current_tool_deployment_state(environment_id)
            .await?;

        Ok(EnvironmentState {
            agent_deployment_details,
            agent_secrets,
            retry_policies,
            tool_deployment,
        })
    }

    /// A live read of the current revision of an OAuth-backed secret refreshes an expired access
    /// token.
    pub async fn get_agent_secret_revision(
        &self,
        environment_id: EnvironmentId,
        owner: AgentSecretOwner,
        agent_secret_id: AgentSecretId,
        path: CanonicalAgentSecretPath,
        selector: AgentSecretRevisionSelector,
        mode: AgentSecretReadMode,
    ) -> Result<Option<AgentSecret>, EnvironmentStateError> {
        let secret = self
            .agent_secret_service
            .get_revision_unchecked(environment_id, owner, agent_secret_id, path, selector, mode)
            .await?;
        match (&secret, selector, mode) {
            (
                Some(AgentSecret { oauth: Some(_), .. }),
                AgentSecretRevisionSelector::Current,
                AgentSecretReadMode::Live,
            ) => Ok(self.oauth_secret_service.current(agent_secret_id).await?),
            _ => Ok(secret),
        }
    }

    pub async fn report_agent_secret_unauthorized(
        &self,
        agent_secret_id: AgentSecretId,
        revision: AgentSecretRevision,
        grant_generation: Uuid,
    ) -> Result<(), EnvironmentStateError> {
        self.oauth_secret_service
            .report_unauthorized(agent_secret_id, revision, grant_generation)
            .await
            .map_err(Into::into)
    }
}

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

use crate::repo::limit::{LimitRepo, LimitRepoError};
use golem_common::SafeDisplay;
use golem_common::base_model::authority::{
    AuthorizationRequest, CatalogOperation, Decision, Denial, Resource, Target,
};
use golem_common::base_model::caller::Principal;
use golem_common::base_model::card::v2::{Directory, Limit, LimitTarget};
use golem_common::model::golem_issuer::GolemIssuer;
use golem_service_base::model::auth::Authorizer;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum LimitServiceError {
    #[error("Limit change denied")]
    Denied(Denial),
    #[error("Invalid limit change request")]
    InvalidRequest,
    #[error("Required authorization facts are unavailable")]
    MissingFacts,
    #[error("Individual agent limits are kept in the agent's oplog")]
    AgentLimit,
    #[error(transparent)]
    Store(#[from] LimitRepoError),
}

impl SafeDisplay for LimitServiceError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::Store(_) => "Internal error".to_string(),
            _ => self.to_string(),
        }
    }
}

/// Environment-scoped and account limits, independent of deployment revisions. Individual
/// agents share the mutation check but keep their limits in their own oplogs.
pub struct LimitService {
    repo: Arc<dyn LimitRepo>,
    golem_issuer: GolemIssuer,
}

impl LimitService {
    pub fn new(repo: Arc<dyn LimitRepo>, golem_issuer: GolemIssuer) -> Self {
        Self { repo, golem_issuer }
    }

    /// Trusted internal lookup. A missing row imposes no cap; empty grants allow nothing.
    pub async fn get(&self, target: &LimitTarget) -> Result<Option<Limit>, LimitServiceError> {
        Self::refuse_agent_storage(target)?;
        Ok(self.repo.get(target).await?)
    }

    pub async fn set(
        &self,
        limit: Limit,
        request: &AuthorizationRequest,
        authorizer: &dyn Authorizer,
        directory: &(dyn Directory + Sync),
    ) -> Result<(), LimitServiceError> {
        Self::refuse_agent_storage(&limit.target)?;
        self.check_change(&limit.target, request, authorizer, directory)
            .await?;
        Ok(self.repo.set(&limit).await?)
    }

    pub async fn remove(
        &self,
        target: &LimitTarget,
        request: &AuthorizationRequest,
        authorizer: &dyn Authorizer,
        directory: &(dyn Directory + Sync),
    ) -> Result<bool, LimitServiceError> {
        Self::refuse_agent_storage(target)?;
        self.check_change(target, request, authorizer, directory)
            .await?;
        Ok(self.repo.remove(target).await?)
    }

    /// Checks permission only. An individual agent's executor records an authorized change;
    /// this method neither stores that change nor provides an audit record.
    ///
    /// An individual agent target needs the agent's place in the directory, and the request's
    /// target must carry the limit target's fingerprint. Both hold also for an agent that a
    /// creation allocates and has not committed yet.
    pub async fn check_change(
        &self,
        target: &LimitTarget,
        request: &AuthorizationRequest,
        authorizer: &dyn Authorizer,
        directory: &(dyn Directory + Sync),
    ) -> Result<(), LimitServiceError> {
        use CatalogOperation::{LimitAccount, LimitAgent, LimitAgentType, LimitTool};
        let [part] = request.operation.parts() else {
            return Err(LimitServiceError::InvalidRequest);
        };
        let matches = part.resource == Resource::None
            && match (target, request.operation.name(), &part.target) {
                (LimitTarget::Account(id), LimitAccount, Target::Account(account)) => {
                    *id == account.account_id
                }
                (
                    LimitTarget::AgentType {
                        environment_id,
                        agent_type,
                    },
                    LimitAgentType,
                    Target::AgentType(agent),
                ) => *environment_id == agent.environment_id && *agent_type == agent.agent_type,
                (
                    LimitTarget::Tool {
                        environment_id,
                        tool_name,
                    },
                    LimitTool,
                    Target::Tool(tool),
                ) => *environment_id == tool.environment_id && *tool_name == tool.tool_name,
                (
                    LimitTarget::Agent {
                        agent_id,
                        fingerprint,
                    },
                    LimitAgent,
                    Target::Agent(agent),
                ) => *agent_id == agent.agent_id && Some(*fingerprint) == agent.fingerprint,
                _ => false,
            };
        if !matches {
            return Err(LimitServiceError::InvalidRequest);
        }
        if directory.golem_issuer() != self.golem_issuer.as_str() {
            return Err(LimitServiceError::MissingFacts);
        }
        if let Target::Agent(agent) = &part.target {
            let place = directory
                .agent(&agent.agent_id)
                .ok_or(LimitServiceError::MissingFacts)?;
            let environment = directory
                .environment(&agent.environment_id)
                .ok_or(LimitServiceError::MissingFacts)?;
            if place.environment != environment || place.agent_type != agent.agent_type {
                return Err(LimitServiceError::InvalidRequest);
            }
        }
        self.refuse_enclosing(target, &request.principal, directory)?;
        match authorizer.decide(request).await {
            Decision::Allow(_) => Ok(()),
            Decision::Deny(denial) => Err(LimitServiceError::Denied(denial)),
        }
    }

    fn refuse_agent_storage(target: &LimitTarget) -> Result<(), LimitServiceError> {
        if matches!(target, LimitTarget::Agent { .. }) {
            Err(LimitServiceError::AgentLimit)
        } else {
            Ok(())
        }
    }

    fn refuse_enclosing(
        &self,
        target: &LimitTarget,
        principal: &Principal,
        directory: &dyn Directory,
    ) -> Result<(), LimitServiceError> {
        let issuer = self.golem_issuer.as_str();
        let local = match principal {
            Principal::Account(account) => account.issuer == issuer,
            Principal::Agent(agent) => agent.issuer == issuer,
            Principal::Tool(tool) => tool.issuer == issuer,
            Principal::User(_) | Principal::Anonymous => false,
        };
        if !local {
            return Ok(());
        }
        let encloses = match target {
            LimitTarget::Account(id) => {
                let target_path = directory
                    .account_path(id)
                    .ok_or(LimitServiceError::MissingFacts)?;
                let principal_path = match principal {
                    Principal::Account(account) => directory.account_path(&account.account_id),
                    Principal::Agent(agent) => directory
                        .environment(&agent.environment_id)
                        .map(|place| place.account),
                    Principal::Tool(tool) => directory
                        .environment(&tool.environment_id)
                        .map(|place| place.account),
                    _ => None,
                }
                .ok_or(LimitServiceError::MissingFacts)?;
                target_path.contains(&principal_path)
            }
            LimitTarget::AgentType {
                environment_id,
                agent_type,
            } => {
                matches!(principal, Principal::Agent(agent) if agent.environment_id == *environment_id && agent.agent_type == *agent_type)
            }
            LimitTarget::Tool {
                environment_id,
                tool_name,
            } => {
                matches!(principal, Principal::Tool(tool) if tool.environment_id == *environment_id && tool.tool_name == *tool_name)
            }
            LimitTarget::Agent { agent_id, .. } => {
                matches!(principal, Principal::Agent(agent) if agent.address == *agent_id)
            }
        };
        if encloses {
            Err(LimitServiceError::Denied(Denial::Forbidden {
                missing_grant: None,
            }))
        } else {
            Ok(())
        }
    }
}

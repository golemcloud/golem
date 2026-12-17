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

use crate::repo::deployment::DeploymentRepo;
use crate::repo::model::deployment::DeployRepoError;
use crate::services::application::ApplicationError;
use crate::services::decision::{
    Decisions, agent_type_target, environment_target_of, hide_refusal, refused_check,
};
use crate::services::deployment::environment_check;
use crate::services::environment::{EnvironmentError, EnvironmentService, environment_view_check};
use crate::services::native_tool_catalog::NativeToolCatalog;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::agent::DeployedRegisteredAgentType;
use golem_common::model::agent::ResolvedAgentType;
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{
    CatalogOperation, EnvironmentTarget, Operation, OperationShapeError, Resource,
};
use golem_common::model::card::owner::{AgentOwnerLeafPattern, AgentOwnerPattern};
use golem_common::model::card::{
    AgentResourcePattern, AgentVerb, ClassPermissionTarget, EnvironmentVerb, PermissionTarget,
};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::deployment::{
    CurrentDeploymentRevision, DeploymentPlan, DeploymentRevision, DeploymentSummary,
    DeploymentVersion,
};
use golem_common::model::environment::{Environment, EnvironmentName};
use golem_common::model::tool::{
    DeployedRegisteredTool, RegisteredTool, ToolDeploymentState, ToolName,
};
use golem_common::model::tool_middleware::{RegisteredToolMiddleware, ToolMiddlewareName};
use golem_common::schema::AgentTypeKind;
use golem_common::{
    SafeDisplay, error_forwarding,
    model::{deployment::Deployment, environment::EnvironmentId},
};
use golem_service_base::model::auth::tool_invocation::{
    ImportedToolInvocation, ToolTypeIdAllocation,
};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::model::component::Component;
use golem_service_base::repo::RepoError;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum DeploymentError {
    #[error("Parent environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Deployment {0} not found in the environment")]
    DeploymentNotFound(DeploymentRevision),
    #[error("Agent type {0} not found")]
    AgentTypeNotFound(String),
    #[error("Tool {0} not found")]
    ToolNotFound(ToolName),
    #[error("Tool middleware {0} not found")]
    ToolMiddlewareNotFound(ToolMiddlewareName),
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for DeploymentError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::DeploymentNotFound(_) => self.to_string(),
            Self::AgentTypeNotFound(_) => self.to_string(),
            Self::ToolNotFound(_) => self.to_string(),
            Self::ToolMiddlewareNotFound(_) => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    DeploymentError,
    DeployRepoError,
    RepoError,
    EnvironmentError,
    ApplicationError,
);

pub struct DeploymentService {
    environment_service: Arc<EnvironmentService>,
    deployment_repo: Arc<dyn DeploymentRepo>,
    native_tool_catalog: Arc<NativeToolCatalog>,
    decisions: Decisions,
}

impl DeploymentService {
    pub fn new(
        environment_service: Arc<EnvironmentService>,
        deployment_repo: Arc<dyn DeploymentRepo>,
        native_tool_catalog: Arc<NativeToolCatalog>,
        decisions: Decisions,
    ) -> Self {
        Self {
            environment_service,
            deployment_repo,
            native_tool_catalog,
            decisions,
        }
    }

    /// The environment `environment_id`, without an access check, as the parent of a deployment
    /// read: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, DeploymentError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    DeploymentError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })
    }

    /// Decides `operation` with `resource` on the environment `environment_id`: today's view
    /// check of the environment, whose refusal is "parent environment not found", then today's
    /// check of `verb`, whose refusal keeps its error. Returns the environment.
    async fn decide_in_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
        operation: CatalogOperation,
        resource: Resource,
        verb: EnvironmentVerb,
    ) -> Result<Environment, DeploymentError> {
        let environment = self.parent_environment(environment_id).await?;
        self.decisions
            .decide_in_environment(
                auth,
                operation,
                resource,
                &environment,
                vec![environment_check(&environment, verb)],
                || DeploymentError::ParentEnvironmentNotFound(environment_id),
            )
            .await?;
        Ok(environment)
    }

    /// The deployment `deployment_revision` of the environment `environment_id`, and the
    /// environment, under one decision of the operation that `operation` builds from the
    /// environment. The decision makes today's checks in today's order: the environment's view,
    /// whose refusal is "parent environment not found", the deployment's view, whose refusal is
    /// "deployment not found", then `checks`, whose refusals keep their errors. Today's code
    /// looks the deployment up before `checks`, so a missing deployment is "deployment not
    /// found" even when `checks` refuse.
    pub(crate) async fn decide_on_deployment(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
        operation: impl FnOnce(&Environment) -> Result<Operation, OperationShapeError>,
        checks: impl FnOnce(&Environment) -> Vec<PermissionTarget>,
    ) -> Result<(Deployment, Environment), DeploymentError> {
        let environment = self.parent_environment(environment_id).await?;
        let view = environment_view_check(&environment);
        let view_deployment = environment_check(&environment, EnvironmentVerb::ViewDeployment);
        let decided = self
            .decisions
            .decide_checks(
                auth,
                operation(&environment),
                [view.clone(), view_deployment.clone()]
                    .into_iter()
                    .chain(checks(&environment))
                    .collect(),
            )
            .await;
        let later_refusal = match decided {
            Ok(_) => None,
            Err(error) => match refused_check(&error) {
                Some(check) if *check == view => {
                    return Err(DeploymentError::ParentEnvironmentNotFound(environment_id));
                }
                Some(check) if *check == view_deployment => {
                    return Err(DeploymentError::DeploymentNotFound(deployment_revision));
                }
                Some(_) => Some(error),
                None => return Err(error.into()),
            },
        };

        let deployment: Deployment = self
            .deployment_repo
            .get_deployment_revision(environment_id.0, deployment_revision.into())
            .await?
            .ok_or(DeploymentError::DeploymentNotFound(deployment_revision))?
            .try_into()?;

        match later_refusal {
            Some(error) => Err(error.into()),
            None => Ok((deployment, environment)),
        }
    }

    pub async fn list_environment_type_ids(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<
        Vec<(
            golem_common::model::type_id::TypeIdKind,
            String,
            golem_common::model::type_id::TypeId,
        )>,
        DeploymentError,
    > {
        self.deployment_repo
            .list_environment_type_ids(environment_id.0)
            .await?
            .into_iter()
            .map(|row| row.into_model().map_err(Into::into))
            .collect()
    }

    pub async fn list_retained_agent_types(
        &self,
        environment_id: EnvironmentId,
        name: &AgentTypeName,
    ) -> Result<Vec<DeployedRegisteredAgentType>, DeploymentError> {
        self.deployment_repo
            .list_retained_agent_types(environment_id.0, &name.0)
            .await?
            .into_iter()
            .map(|record| record.try_into().map_err(Into::into))
            .collect()
    }

    /// Authorizes viewing the environment. A deleted environment is still authorized for the
    /// callers that could view it, so its agents are not found for them, while an environment
    /// that never existed is not found for every caller.
    pub async fn authorize_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<(), DeploymentError> {
        let environment = self
            .environment_service
            .get(environment_id, true, &AuthCtx::system())
            .await
            .map_err(|error| match error {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    DeploymentError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;
        // The refusal is not hidden: the environment's existence is not what this answers.
        self.decisions
            .decide(
                auth,
                Operation::single(
                    CatalogOperation::ViewEnvironment,
                    Resource::None,
                    environment_target_of(&environment),
                ),
                environment_view_check(&environment),
            )
            .await?;
        Ok(())
    }

    pub async fn resolve_type_id(
        &self,
        environment_id: EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
    ) -> Result<Option<(golem_common::model::type_id::TypeIdKind, String)>, DeploymentError> {
        self.deployment_repo
            .get_environment_type_id(environment_id.0, type_id.into())
            .await?
            .map(|row| {
                row.into_model()
                    .map(|(kind, name, _)| (kind, name))
                    .map_err(Into::into)
            })
            .transpose()
    }

    pub async fn imported_tool_allocation_epoch(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<i64, DeploymentError> {
        Ok(self
            .deployment_repo
            .get_http_routing_epoch(environment_id.0)
            .await?)
    }

    /// Called after selecting and validating one command against trusted deployment metadata.
    pub async fn allocate_imported_tool_type_id(
        &self,
        invocation: &ImportedToolInvocation,
        component: &Component,
        auth: &AuthCtx,
        expected_epoch: i64,
    ) -> Result<ToolTypeIdAllocation, DeploymentError> {
        Ok(self
            .deployment_repo
            .allocate_imported_tool_type_id(invocation, component, auth, expected_epoch)
            .await?)
    }

    pub async fn resolve_tool_type_id(
        &self,
        environment_id: EnvironmentId,
        tool_name: &ToolName,
    ) -> Result<Option<golem_common::model::type_id::TypeId>, DeploymentError> {
        self.deployment_repo
            .get_environment_tool_type_id(environment_id.0, tool_name.as_str())
            .await?
            .map(|row| row.into_model().map(|(_, _, id)| id).map_err(Into::into))
            .transpose()
    }

    pub async fn list_deployments(
        &self,
        environment_id: EnvironmentId,
        version: Option<DeploymentVersion>,
        auth: &AuthCtx,
    ) -> Result<Vec<Deployment>, DeploymentError> {
        self.decide_in_environment(
            environment_id,
            auth,
            CatalogOperation::ListEnvironmentDeployments,
            Resource::None,
            EnvironmentVerb::ViewDeployment,
        )
        .await?;

        let deployments = self
            .deployment_repo
            .list_deployment_revisions(environment_id.0, version.as_ref().map(|v| v.0.as_str()))
            .await?
            .into_iter()
            .map(Deployment::try_from)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(deployments)
    }

    pub async fn get_deployment(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<Deployment, DeploymentError> {
        let (deployment, _) = self
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                |environment| {
                    Operation::single(
                        CatalogOperation::ViewEnvironmentDeployment,
                        Resource::Revision(deployment_revision.get()),
                        environment_target_of(environment),
                    )
                },
                |_| vec![],
            )
            .await?;
        Ok(deployment)
    }

    pub async fn get_current_deployment_plan(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<DeploymentPlan, DeploymentError> {
        let environment = self
            .decide_in_environment(
                environment_id,
                auth,
                CatalogOperation::ViewEnvironmentDeploymentPlan,
                Resource::None,
                EnvironmentVerb::ViewDeploymentPlan,
            )
            .await?;

        let mut staged_identity = self
            .deployment_repo
            .get_staged_identity(environment_id.0)
            .await?;
        staged_identity.middleware.compatibility_mode = environment.tool_compatibility_mode;
        let mut summary: DeploymentPlan = staged_identity
            .into_plan(environment.current_deployment.as_ref().map(|e| e.revision))?;

        summary.ambient_tools = self.native_tool_catalog.plan_entries();

        Ok(summary)
    }

    pub async fn get_deployment_summary(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<DeploymentSummary, DeploymentError> {
        self.decide_in_environment(
            environment_id,
            auth,
            CatalogOperation::ViewDeploymentSummary,
            Resource::Revision(deployment_revision.get()),
            EnvironmentVerb::ViewDeploymentPlan,
        )
        .await?;

        let summary: DeploymentSummary = self
            .deployment_repo
            .get_deployment_identity(environment_id.0, deployment_revision.into())
            .await?
            .ok_or(DeploymentError::DeploymentNotFound(deployment_revision))?
            .try_into()?;

        Ok(summary)
    }

    pub async fn get_deployed_agent_type(
        &self,
        environment_id: EnvironmentId,
        agent_type_name: &AgentTypeName,
    ) -> Result<DeployedRegisteredAgentType, DeploymentError> {
        let agent_type = self
            .deployment_repo
            .get_deployed_agent_type(environment_id.0, &agent_type_name.0)
            .await?
            .ok_or(DeploymentError::AgentTypeNotFound(
                agent_type_name.0.clone(),
            ))?
            .try_into()?;

        Ok(agent_type)
    }

    pub async fn list_deployed_agent_types(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Vec<DeployedRegisteredAgentType>, DeploymentError> {
        let agent_types = self
            .deployment_repo
            .list_deployed_agent_types(environment_id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<_, _>>()?;

        Ok(agent_types)
    }

    pub async fn get_latest_deployed_agent_type_by_component_revision(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        agent_type_name: &AgentTypeName,
    ) -> Result<DeployedRegisteredAgentType, DeploymentError> {
        let agent_type = self
            .deployment_repo
            .get_latest_deployed_agent_type_by_component_revision(
                &environment_id.0,
                &component_id.0,
                component_revision.into(),
                &agent_type_name.0,
            )
            .await?
            .ok_or(DeploymentError::AgentTypeNotFound(
                agent_type_name.0.clone(),
            ))?
            .try_into()?;

        Ok(agent_type)
    }

    pub async fn list_latest_deployed_agent_types_by_component_revision(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Vec<DeployedRegisteredAgentType>, DeploymentError> {
        let agent_types = self
            .deployment_repo
            .list_latest_deployed_agent_types_by_component_revision(
                &environment_id.0,
                &component_id.0,
                component_revision.into(),
            )
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<_, _>>()?;

        Ok(agent_types)
    }

    pub async fn get_deployment_agent_type(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        agent_type_name: &AgentTypeName,
        auth: &AuthCtx,
    ) -> Result<DeployedRegisteredAgentType, DeploymentError> {
        let (_, environment) = self
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                |environment| {
                    Operation::single(
                        CatalogOperation::ViewDeployedAgentType,
                        Resource::Name(agent_type_name.0.clone()),
                        environment_target_of(environment),
                    )
                },
                |environment| {
                    vec![environment_check(
                        environment,
                        EnvironmentVerb::ViewAgentTypes,
                    )]
                },
            )
            .await?;

        let agent_types = self
            .deployment_repo
            .get_deployment_agent_type(
                environment_id.0,
                deployment_revision.into(),
                &agent_type_name.0,
            )
            .await?
            .ok_or(DeploymentError::AgentTypeNotFound(
                agent_type_name.0.clone(),
            ))?
            .try_into_deployed(
                environment.owner_account_id,
                environment.owner_account_email,
            )?;

        Ok(agent_types)
    }

    pub async fn list_deployment_agent_types(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<Vec<DeployedRegisteredAgentType>, DeploymentError> {
        let (_, environment) = self
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                |environment| {
                    Operation::single(
                        CatalogOperation::ListDeployedAgentTypes,
                        Resource::None,
                        environment_target_of(environment),
                    )
                },
                |environment| {
                    vec![environment_check(
                        environment,
                        EnvironmentVerb::ViewAgentTypes,
                    )]
                },
            )
            .await?;

        let agent_types = self
            .deployment_repo
            .list_deployment_agent_types(environment_id.0, deployment_revision.into())
            .await?
            .into_iter()
            .map(|r| {
                r.try_into_deployed(
                    environment.owner_account_id,
                    environment.owner_account_email.clone(),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(user_invokable_agent_types(agent_types))
    }

    pub async fn get_deployment_registered_tool(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        tool_name: &ToolName,
        auth: &AuthCtx,
    ) -> Result<DeployedRegisteredTool, DeploymentError> {
        // A tool is named, not designated by an ID, so a caller without `ViewTools` gets a `403`,
        // and only an unknown tool is "not found" (4.1 Rule 3; 5.3 Rule 21).
        self.decide_on_deployment(
            environment_id,
            deployment_revision,
            auth,
            |environment| {
                Operation::single(
                    CatalogOperation::ViewDeployedTool,
                    Resource::Name(tool_name.to_string()),
                    environment_target_of(environment),
                )
            },
            |environment| vec![environment_check(environment, EnvironmentVerb::ViewTools)],
        )
        .await?;

        let registered: RegisteredTool = self
            .deployment_repo
            .get_deployment_registered_tool(
                environment_id.0,
                deployment_revision.into(),
                tool_name.as_str(),
            )
            .await?
            .ok_or_else(|| DeploymentError::ToolNotFound(tool_name.clone()))?
            .try_into()?;

        Ok(registered.into())
    }

    pub async fn list_deployment_registered_tools(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<Vec<DeployedRegisteredTool>, DeploymentError> {
        self.decide_on_deployment(
            environment_id,
            deployment_revision,
            auth,
            |environment| {
                Operation::single(
                    CatalogOperation::ListDeployedTools,
                    Resource::None,
                    environment_target_of(environment),
                )
            },
            |environment| vec![environment_check(environment, EnvironmentVerb::ViewTools)],
        )
        .await?;

        self.deployment_repo
            .list_deployment_registered_tools(environment_id.0, deployment_revision.into())
            .await?
            .into_iter()
            .map(|record| RegisteredTool::try_from(record).map(DeployedRegisteredTool::from))
            .collect::<Result<_, _>>()
            .map_err(Into::into)
    }

    pub async fn list_deployment_registered_tool_middlewares(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<Vec<RegisteredToolMiddleware>, DeploymentError> {
        self.decide_on_deployment(
            environment_id,
            deployment_revision,
            auth,
            |environment| {
                Operation::single(
                    CatalogOperation::ListDeployedToolMiddlewares,
                    Resource::None,
                    environment_target_of(environment),
                )
            },
            |environment| vec![environment_check(environment, EnvironmentVerb::ViewTools)],
        )
        .await?;
        let state: ToolDeploymentState = self
            .deployment_repo
            .get_tool_deployment_state(environment_id.0, deployment_revision.into())
            .await?
            .ok_or(DeploymentError::DeploymentNotFound(deployment_revision))?
            .try_into()?;
        Ok(state.registered_tool_middlewares.into_values().collect())
    }

    pub async fn get_current_tool_deployment_state(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Option<ToolDeploymentState>, DeploymentError> {
        self.deployment_repo
            .get_current_tool_deployment_state(environment_id.0)
            .await?
            .map(TryInto::try_into)
            .transpose()
            .map_err(Into::into)
    }

    pub async fn get_tool_deployment_state_at_revision(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
    ) -> Result<Option<ToolDeploymentState>, DeploymentError> {
        self.deployment_repo
            .get_tool_deployment_state(environment_id.0, deployment_revision.into())
            .await?
            .map(TryInto::try_into)
            .transpose()
            .map_err(Into::into)
    }

    pub async fn get_active_tool_deployment_state_by_component_revision(
        &self,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
    ) -> Result<Option<ToolDeploymentState>, DeploymentError> {
        self.deployment_repo
            .get_active_tool_deployment_state_by_component_revision(
                &environment_id.0,
                &component_id.0,
                component_revision.into(),
            )
            .await?
            .map(TryInto::try_into)
            .transpose()
            .map_err(Into::into)
    }

    pub async fn resolve_agent_type_by_names(
        &self,
        app_name: &ApplicationName,
        environment_name: &EnvironmentName,
        agent_type_name: &AgentTypeName,
        deployment_revision: Option<DeploymentRevision>,
        owner_account_email: Option<&str>,
        auth: &AuthCtx,
    ) -> Result<ResolvedAgentType, DeploymentError> {
        let caller_account_id = auth.access_account_id();

        let record = self
            .deployment_repo
            .resolve_agent_type_by_names(
                caller_account_id.0,
                &app_name.0,
                &environment_name.0,
                &agent_type_name.0,
                deployment_revision.map(|r| r.into()),
                owner_account_email,
            )
            .await?
            .ok_or_else(|| DeploymentError::AgentTypeNotFound(agent_type_name.0.clone()))?;

        let environment_id = EnvironmentId(record.environment_id);

        // A refusal is "not found", so that a caller cannot enumerate agent types.
        let check = PermissionTarget::Agent(ClassPermissionTarget {
            owner: AgentOwnerPattern::Agent {
                account: golem_common::model::account::AccountEmail::new(
                    record.owner_account_email.clone(),
                ),
                application: app_name.clone(),
                environment: environment_name.clone(),
                component: golem_common::model::component::ComponentName(
                    record.component_name.clone(),
                ),
                agent: AgentOwnerLeafPattern::AgentTypeWildcard(agent_type_name.clone()),
            },
            verb: Some(AgentVerb::View),
            resource: AgentResourcePattern::Empty,
        });
        let environment = EnvironmentTarget {
            account_id: AccountId(record.owner_account_id),
            application_id: ApplicationId(record.application_id),
            environment_id,
        };
        self.decisions
            .decide(
                auth,
                Operation::single(
                    CatalogOperation::ViewAgentType,
                    Resource::None,
                    agent_type_target(environment, agent_type_name),
                ),
                check.clone(),
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &check, || {
                    DeploymentError::AgentTypeNotFound(agent_type_name.0.clone())
                })
            })?;

        let deployment_revision: DeploymentRevision = record
            .deployment_revision_id
            .try_into()
            .map_err(DeployRepoError::from)?;
        let current_deployment_revision: Option<CurrentDeploymentRevision> = record
            .current_deployment_revision_id
            .map(CurrentDeploymentRevision::try_from)
            .transpose()
            .map_err(DeploymentError::from)?;
        let deployed: DeployedRegisteredAgentType =
            record.try_into().map_err(DeploymentError::from)?;
        Ok(ResolvedAgentType {
            registered_agent_type: deployed.into(),
            environment_id,
            deployment_revision,
            current_deployment_revision,
        })
    }
}

fn user_invokable_agent_types(
    agent_types: Vec<DeployedRegisteredAgentType>,
) -> Vec<DeployedRegisteredAgentType> {
    agent_types
        .into_iter()
        .filter(|agent_type| agent_type.agent_type.kind != AgentTypeKind::HttpRouter)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::agent::{
        AgentMode, AgentTypeName, RegisteredAgentTypeImplementer, Snapshotting,
    };
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::card::{EffectiveSurface, EnvironmentResourcePattern, GrantSurface};
    use golem_common::model::environment::{EnvironmentName, EnvironmentRevision};
    use golem_common::schema::{AgentConstructorSchema, AgentTypeSchema, InputSchema, SchemaGraph};
    use golem_schema::Empty;
    use test_r::test;

    fn test_environment() -> Environment {
        Environment {
            id: EnvironmentId::new(),
            revision: EnvironmentRevision::INITIAL,
            application_id: ApplicationId::new(),
            application_name: ApplicationName::try_from("app").unwrap(),
            name: EnvironmentName::try_from("dev").unwrap(),
            diff_model_version: 0,
            compatibility_check: false,
            tool_compatibility_mode: Default::default(),
            version_check: false,
            security_overrides: false,
            owner_account_id: AccountId::new(),
            owner_account_email: golem_common::model::account::AccountEmail::new(
                "owner@example.com",
            ),
            current_deployment: None,
        }
    }

    fn environment_permission(
        environment: &Environment,
        verb: EnvironmentVerb,
    ) -> PermissionTarget {
        PermissionTarget::Environment(ClassPermissionTarget {
            verb: Some(verb),
            owner: EnvironmentOwnerPattern::Environment {
                account: environment.owner_account_email.clone(),
                application: environment.application_name.clone(),
                environment: environment.name.clone(),
            },
            resource: EnvironmentResourcePattern::Any,
        })
    }

    fn deployed_agent_type(kind: AgentTypeKind, name: &str) -> DeployedRegisteredAgentType {
        let account_id = AccountId::new();
        let account_email = golem_common::model::account::AccountEmail::new("owner@example.com");
        DeployedRegisteredAgentType {
            type_id: golem_common::model::type_id::TypeId::try_from(1u32).unwrap(),
            agent_type: AgentTypeSchema {
                kind,
                type_name: AgentTypeName(name.to_string()),
                description: String::new(),
                source_language: String::new(),
                schema: SchemaGraph::empty(),
                constructor: AgentConstructorSchema {
                    name: None,
                    description: String::new(),
                    prompt_hint: None,
                    input_schema: InputSchema::Parameters(vec![]),
                },
                methods: vec![],
                dependencies: vec![],
                mode: AgentMode::Durable,
                serial: true,
                http_mount: None,
                snapshotting: Snapshotting::Disabled(Empty {}),
                config: vec![],
                a2a: None,
            },
            implemented_by: RegisteredAgentTypeImplementer {
                component_id: ComponentId::new(),
                component_revision: ComponentRevision::INITIAL,
                component_name: "component".to_string(),
                account_id,
                account_email,
            },
            webhook_prefix_authority_and_path: None,
        }
    }

    #[test]
    fn tooling_corpus_filters_the_public_agent_type_catalog_by_kind() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
        ))
        .unwrap();
        let id = "tooling-router-catalog";
        let case = corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["id"] == id)
            .unwrap();
        let router = deployed_agent_type(AgentTypeKind::HttpRouter, "Router");
        let regular = deployed_agent_type(AgentTypeKind::Regular, "Regular");
        let visible = user_invokable_agent_types(vec![router, regular.clone()]);

        assert_eq!(
            visible
                .iter()
                .any(|agent| agent.agent_type.kind == AgentTypeKind::HttpRouter),
            case["expect"]["included"].as_bool().unwrap(),
            "{id}"
        );
        assert_eq!(visible, vec![regular], "{id}: regular control");
    }

    /// A tool is named, not designated by an ID, so a denied lookup is a `403` (4.1 Rule 3),
    /// and it names no grant to a caller that may not view the tool.
    #[test]
    fn get_tool_authorization_failure_is_forbidden() {
        let environment = test_environment();
        let auth = AuthCtx::agent_with_effective_surface(
            environment.owner_account_id,
            environment.owner_account_email.clone(),
            EffectiveSurface {
                source_card_ids: Vec::new(),
                lower: vec![GrantSurface {
                    positive: vec![environment_permission(
                        &environment,
                        EnvironmentVerb::ViewDeployment,
                    )],
                    negative: Vec::new(),
                }],
                upper: Vec::new(),
            },
        );

        assert!(
            auth.authorize_permission(&environment_check(
                &environment,
                EnvironmentVerb::ViewDeployment
            ))
            .is_ok()
        );
        // The refusal of today's tool check, as the decision of a tool read answers it.
        let denied = DeploymentError::Unauthorized(
            auth.authorize_permission(&environment_check(&environment, EnvironmentVerb::ViewTools))
                .unwrap_err(),
        );
        assert!(
            matches!(denied, DeploymentError::Unauthorized(_)),
            "{denied:?}"
        );
        match crate::api::error::ApiError::from(denied) {
            crate::api::error::ApiError::Forbidden(body) => {
                assert_eq!(
                    body.0.code,
                    golem_common::base_model::api::error_code::AUTH_FORBIDDEN
                );
                assert_eq!(
                    body.0.error,
                    golem_service_base::model::auth::denial::FORBIDDEN_MESSAGE
                );
            }
            other => panic!("expected 403, got {other:?}"),
        }
    }
}

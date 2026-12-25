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

use super::deployment::{DeploymentError, DeploymentService};
use super::domain_registration::{
    DomainRegistrationError, DomainRegistrationService, domain_registration_check,
    environment_owner,
};
use super::environment::{EnvironmentError, EnvironmentService, environment_view_check};
use crate::repo::http_api_deployment::HttpApiDeploymentRepo;
use crate::repo::mcp_deployment::McpDeploymentRepo;
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::model::mcp_deployment::{
    McpDeploymentAuthExtRevisionRecord, McpDeploymentRepoError, McpDeploymentRevisionRecord,
};
use crate::services::decision::{Decisions, environment_target_of, hide_refusal, refused_check};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{
    CatalogOperation, EnvironmentTarget, McpDeploymentTarget, Operation, OperationShapeError,
    Resource, Target,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentDomainRegistrationVerb, EnvironmentMcpDeploymentName,
    EnvironmentMcpDeploymentResourcePattern, EnvironmentMcpDeploymentVerb, PermissionTarget,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::mcp_deployment::{
    McpDeployment, McpDeploymentCreation, McpDeploymentId, McpDeploymentRevision,
    McpDeploymentUpdate,
};
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::repo::RepoError;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum McpDeploymentError {
    #[error("Environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("MCP deployment for id {0} not found")]
    McpDeploymentNotFound(McpDeploymentId),
    #[error("MCP deployment for domain {0} not found")]
    McpDeploymentByDomainNotFound(Domain),
    #[error("Deployment revision {0} does not exist")]
    DeploymentRevisionNotFound(DeploymentRevision),
    #[error("MCP deployment for domain {0} already exists in this environment")]
    McpDeploymentForDomainAlreadyExists(Domain),
    #[error("Domain {0} is not registered")]
    DomainNotRegistered(Domain),
    #[error(
        "Domain {0} already has an HTTP API deployment; a domain may hold an HTTP API deployment or an MCP deployment, not both"
    )]
    DomainHasHttpApiDeployment(Domain),
    #[error(
        "Domain {domain} cannot be used for an MCP deployment. Only {direct_only_fragment}subdomains of {available_domain} may be used.",
        direct_only_fragment = if !allow_arbitrary_subdomains { "direct " } else { "" }
    )]
    DomainNotValidForMcp {
        domain: Domain,
        available_domain: String,
        allow_arbitrary_subdomains: bool,
    },
    #[error("Concurrent update attempt")]
    ConcurrentUpdate,
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

/// Today's check of `verb` on the MCP deployment of `domain` in the environment of `owner`.
pub(super) fn mcp_deployment_check(
    owner: EnvironmentOwnerPattern,
    domain: Option<&Domain>,
    verb: EnvironmentMcpDeploymentVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentMcpDeployment(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: domain
            .map(|domain| {
                EnvironmentMcpDeploymentResourcePattern::Name(EnvironmentMcpDeploymentName(
                    domain.0.clone(),
                ))
            })
            .unwrap_or(EnvironmentMcpDeploymentResourcePattern::Any),
    })
}

/// The target of a part with `resource` on the MCP deployment of `record`. A part on one
/// revision names the deployment by its ID, so that the same revision of two deployments gives
/// two targets. Every other part names the deployment's domain as its resource, in the
/// environment.
fn target_of_record(record: &McpDeploymentAuthExtRevisionRecord, resource: &Resource) -> Target {
    let environment = EnvironmentTarget {
        account_id: AccountId(record.owner_account_id),
        application_id: ApplicationId(record.application_id),
        environment_id: EnvironmentId(record.deployment.environment_id),
    };
    match resource {
        Resource::Revision(_) => Target::McpDeployment(McpDeploymentTarget {
            environment,
            mcp_deployment_id: McpDeploymentId(record.deployment.revision.mcp_deployment_id),
            domain: Domain(record.deployment.domain.clone()),
        }),
        _ => Target::Environment(environment),
    }
}

fn environment_owner_from_deployment(
    deployment: &McpDeploymentAuthExtRevisionRecord,
) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: AccountEmail::new(deployment.owner_account_email.clone()),
        application: ApplicationName(deployment.application_name.clone()),
        environment: EnvironmentName(deployment.environment_name.clone()),
    }
}

impl SafeDisplay for McpDeploymentError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::McpDeploymentNotFound(_) => self.to_string(),
            Self::McpDeploymentByDomainNotFound(_) => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::DeploymentRevisionNotFound(_) => self.to_string(),
            Self::McpDeploymentForDomainAlreadyExists(_) => self.to_string(),
            Self::DomainNotRegistered(_) => self.to_string(),
            Self::DomainHasHttpApiDeployment(_) => self.to_string(),
            Self::DomainNotValidForMcp { .. } => self.to_string(),
            Self::ConcurrentUpdate => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    McpDeploymentError,
    McpDeploymentRepoError,
    RepoError,
    EnvironmentError,
    DeploymentError,
    DomainRegistrationError,
);

pub struct McpDeploymentService {
    mcp_deployment_repo: Arc<dyn McpDeploymentRepo>,
    http_api_deployment_repo: Arc<dyn HttpApiDeploymentRepo>,
    environment_service: Arc<EnvironmentService>,
    deployment_service: Arc<DeploymentService>,
    domain_registration_service: Arc<DomainRegistrationService>,
    decisions: Decisions,
}

impl McpDeploymentService {
    pub fn new(
        mcp_deployment_repo: Arc<dyn McpDeploymentRepo>,
        http_api_deployment_repo: Arc<dyn HttpApiDeploymentRepo>,
        environment_service: Arc<EnvironmentService>,
        deployment_service: Arc<DeploymentService>,
        domain_registration_service: Arc<DomainRegistrationService>,
        decisions: Decisions,
    ) -> Self {
        Self {
            mcp_deployment_repo,
            http_api_deployment_repo,
            environment_service,
            deployment_service,
            domain_registration_service,
            decisions,
        }
    }

    /// The environment `environment_id`, without an access check, as the parent of an MCP
    /// deployment: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, McpDeploymentError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(id) => {
                    McpDeploymentError::ParentEnvironmentNotFound(id)
                }
                other => other.into(),
            })
    }

    /// Decides `operation` with `resource` on the MCP deployment of `record`: today's view check
    /// of the deployment, whose refusal is "MCP deployment not found", then today's check of
    /// `verb`, whose refusal keeps its error.
    async fn decide_on_record(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        resource: Resource,
        record: &McpDeploymentAuthExtRevisionRecord,
        verb: Option<EnvironmentMcpDeploymentVerb>,
        mcp_deployment_id: McpDeploymentId,
    ) -> Result<(), McpDeploymentError> {
        let owner = environment_owner_from_deployment(record);
        let domain = Domain(record.deployment.domain.clone());
        let view = mcp_deployment_check(
            owner.clone(),
            Some(&domain),
            EnvironmentMcpDeploymentVerb::View,
        );
        let checks = std::iter::once(view.clone())
            .chain(verb.map(|verb| mcp_deployment_check(owner, Some(&domain), verb)))
            .collect();
        let target = target_of_record(record, &resource);
        self.decisions
            .decide_checks(auth, Operation::single(operation, resource, target), checks)
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    McpDeploymentError::McpDeploymentNotFound(mcp_deployment_id)
                })
            })?;
        Ok(())
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: McpDeploymentCreation,
        auth: &AuthCtx,
    ) -> Result<McpDeployment, McpDeploymentError> {
        let environment = self.parent_environment(environment_id).await?;

        // Today's checks in today's order: the environment's view, the deployment's create, then
        // the view of the domain's registration, which a caller needs to deploy on the domain.
        let environment_view = environment_view_check(&environment);
        let registration_view = domain_registration_check(
            environment_owner(&environment),
            Some(&data.domain),
            EnvironmentDomainRegistrationVerb::View,
        );
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::CreateMcpDeployment,
                    Resource::Name(data.domain.0.clone()),
                    environment_target_of(&environment),
                ),
                vec![
                    environment_view.clone(),
                    mcp_deployment_check(
                        environment_owner(&environment),
                        Some(&data.domain),
                        EnvironmentMcpDeploymentVerb::Create,
                    ),
                    registration_view.clone(),
                ],
            )
            .await
            .map_err(|error| match refused_check(&error) {
                Some(check) if *check == environment_view => {
                    McpDeploymentError::ParentEnvironmentNotFound(environment_id)
                }
                Some(check) if *check == registration_view => {
                    McpDeploymentError::DomainNotRegistered(data.domain.clone())
                }
                _ => error.into(),
            })?;

        self.domain_registration_service
            .get_in_environment_unchecked(environment_id, &data.domain)
            .await
            .map_err(|err| match err {
                DomainRegistrationError::DomainRegistrationByDomainNotFound(domain) => {
                    McpDeploymentError::DomainNotRegistered(domain)
                }
                other => other.into(),
            })?;

        self.domain_registration_service
            .validate_domain_for_mcp(&data.domain)
            .map_err(|err| match err {
                DomainRegistrationError::DomainNotValidForMcp {
                    domain,
                    available_domain,
                    allow_arbitrary_subdomains,
                } => McpDeploymentError::DomainNotValidForMcp {
                    domain,
                    available_domain,
                    allow_arbitrary_subdomains,
                },
                other => other.into(),
            })?;

        if self
            .http_api_deployment_repo
            .get_staged_by_domain(environment_id.0, &data.domain.0)
            .await?
            .is_some()
        {
            return Err(McpDeploymentError::DomainHasHttpApiDeployment(data.domain));
        }

        let id = McpDeploymentId::new();
        let record = McpDeploymentRevisionRecord::creation(
            id,
            auth.actor_account_id(),
            data.agents,
            data.tools,
        )?;

        let stored_mcp_deployment: McpDeployment = self
            .mcp_deployment_repo
            .create(environment_id.0, &data.domain.0, record)
            .await
            .map_err(|err| match err {
                McpDeploymentRepoError::ConcurrentModification => {
                    McpDeploymentError::ConcurrentUpdate
                }
                McpDeploymentRepoError::McpDeploymentViolatesUniqueness => {
                    McpDeploymentError::McpDeploymentForDomainAlreadyExists(data.domain)
                }
                other => other.into(),
            })?
            .try_into()?;

        Ok(stored_mcp_deployment)
    }

    pub async fn update(
        &self,
        mcp_deployment_id: McpDeploymentId,
        update: McpDeploymentUpdate,
        auth: &AuthCtx,
    ) -> Result<McpDeployment, McpDeploymentError> {
        let deployment_record = self
            .mcp_deployment_repo
            .get_staged_by_id(mcp_deployment_id.0)
            .await?
            .ok_or(McpDeploymentError::McpDeploymentNotFound(mcp_deployment_id))?;

        self.decide_on_record(
            auth,
            CatalogOperation::UpdateMcpDeployment,
            Resource::Name(deployment_record.deployment.domain.clone()),
            &deployment_record,
            Some(EnvironmentMcpDeploymentVerb::Update),
            mcp_deployment_id,
        )
        .await?;

        let mut mcp_deployment: McpDeployment = deployment_record.deployment.try_into()?;

        if update.current_revision != mcp_deployment.revision {
            Err(McpDeploymentError::ConcurrentUpdate)?
        };

        mcp_deployment.revision = mcp_deployment.revision.next()?;
        if let Some(agents) = update.agents {
            mcp_deployment.agents = agents;
        };
        if let Some(tools) = update.tools {
            mcp_deployment.tools = tools;
        };

        let record = McpDeploymentRevisionRecord::from_model(
            mcp_deployment,
            DeletableRevisionAuditFields::new(auth.actor_account_id().0),
        )?;

        let stored_mcp_deployment: McpDeployment = self
            .mcp_deployment_repo
            .update(record)
            .await
            .map_err(|err| match err {
                McpDeploymentRepoError::ConcurrentModification => {
                    McpDeploymentError::ConcurrentUpdate
                }
                other => other.into(),
            })?
            .try_into()?;

        Ok(stored_mcp_deployment)
    }

    pub async fn delete(
        &self,
        mcp_deployment_id: McpDeploymentId,
        current_revision: McpDeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<(), McpDeploymentError> {
        let deployment_record = self
            .mcp_deployment_repo
            .get_staged_by_id(mcp_deployment_id.0)
            .await?
            .ok_or(McpDeploymentError::McpDeploymentNotFound(mcp_deployment_id))?;

        self.decide_on_record(
            auth,
            CatalogOperation::DeleteMcpDeployment,
            Resource::Name(deployment_record.deployment.domain.clone()),
            &deployment_record,
            Some(EnvironmentMcpDeploymentVerb::Delete),
            mcp_deployment_id,
        )
        .await?;

        let mcp_deployment: McpDeployment = deployment_record.deployment.try_into()?;

        if current_revision != mcp_deployment.revision {
            Err(McpDeploymentError::ConcurrentUpdate)?
        };

        self.mcp_deployment_repo
            .delete(
                auth.actor_account_id().0,
                mcp_deployment_id.0,
                current_revision.next()?.into(),
            )
            .await
            .map_err(|err| match err {
                McpDeploymentRepoError::ConcurrentModification => {
                    McpDeploymentError::ConcurrentUpdate
                }
                other => other.into(),
            })?;

        Ok(())
    }

    pub async fn get_staged(
        &self,
        mcp_deployment_id: McpDeploymentId,
        auth: &AuthCtx,
    ) -> Result<McpDeployment, McpDeploymentError> {
        let deployment_record = self
            .mcp_deployment_repo
            .get_staged_by_id(mcp_deployment_id.0)
            .await?
            .ok_or(McpDeploymentError::McpDeploymentNotFound(mcp_deployment_id))?;

        self.decide_on_record(
            auth,
            CatalogOperation::ViewMcpDeployment,
            Resource::Name(deployment_record.deployment.domain.clone()),
            &deployment_record,
            None,
            mcp_deployment_id,
        )
        .await?;

        Ok(deployment_record.deployment.try_into()?)
    }

    pub async fn list_staged(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<McpDeployment>, McpDeploymentError> {
        let environment = self.parent_environment(environment_id).await?;
        let view = environment_view_check(&environment);
        self.decisions
            .decide(auth, list_mcp_deployments(&environment), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    McpDeploymentError::ParentEnvironmentNotFound(environment_id)
                })
            })?;

        self.list_staged_for_environment(&environment, auth).await
    }

    pub async fn list_staged_for_environment(
        &self,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<Vec<McpDeployment>, McpDeploymentError> {
        let mcp_deployments: Vec<McpDeployment> = self
            .mcp_deployment_repo
            .list_staged(environment.id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<Vec<_>, _>>()?;

        self.visible(environment, mcp_deployments, auth).await
    }

    pub async fn get_staged_by_domain(
        &self,
        environment_id: EnvironmentId,
        domain: &Domain,
        auth: &AuthCtx,
    ) -> Result<McpDeployment, McpDeploymentError> {
        let environment = self.parent_environment(environment_id).await?;
        let record = self
            .mcp_deployment_repo
            .get_staged_by_domain(environment_id.0, &domain.0)
            .await?;
        let environment_view = environment_view_check(&environment);
        let view = mcp_deployment_check(
            environment_owner(&environment),
            Some(domain),
            EnvironmentMcpDeploymentVerb::View,
        );
        self.decisions
            .for_target(record.is_some())
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::ViewMcpDeployment,
                    Resource::Name(domain.0.clone()),
                    environment_target_of(&environment),
                ),
                vec![environment_view.clone(), view.clone()],
            )
            .await
            .map_err(|error| match refused_check(&error) {
                Some(check) if *check == environment_view => {
                    McpDeploymentError::ParentEnvironmentNotFound(environment_id)
                }
                Some(check) if *check == view => {
                    McpDeploymentError::McpDeploymentByDomainNotFound(domain.clone())
                }
                _ => error.into(),
            })?;

        let mcp_deployment: McpDeployment = record
            .ok_or(McpDeploymentError::McpDeploymentByDomainNotFound(
                domain.clone(),
            ))?
            .try_into()?;

        Ok(mcp_deployment)
    }

    pub async fn get_revision(
        &self,
        mcp_deployment_id: McpDeploymentId,
        revision: McpDeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<McpDeployment, McpDeploymentError> {
        let deployment_record = self
            .mcp_deployment_repo
            .get_by_id_and_revision(mcp_deployment_id.0, revision.into())
            .await?
            .filter(|record| !record.deployment.revision.audit.deleted)
            .ok_or(McpDeploymentError::McpDeploymentNotFound(mcp_deployment_id))?;

        self.decide_on_record(
            auth,
            CatalogOperation::ViewMcpDeploymentRevision,
            Resource::Revision(revision.get()),
            &deployment_record,
            None,
            mcp_deployment_id,
        )
        .await?;

        Ok(deployment_record.deployment.try_into()?)
    }

    pub async fn get_in_deployment_by_domain(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        domain: &Domain,
        auth: &AuthCtx,
    ) -> Result<McpDeployment, McpDeploymentError> {
        let record = self
            .mcp_deployment_repo
            .get_in_deployment_by_domain(environment_id.0, deployment_revision.into(), &domain.0)
            .await?;
        self.deployment_service
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                record.is_some(),
                |environment| {
                    Operation::single(
                        CatalogOperation::ViewMcpDeployment,
                        Resource::Name(domain.0.clone()),
                        environment_target_of(environment),
                    )
                },
                |environment| {
                    vec![mcp_deployment_check(
                        environment_owner(environment),
                        Some(domain),
                        EnvironmentMcpDeploymentVerb::View,
                    )]
                },
            )
            .await
            .map_err(|err| match err {
                // The deployment's own checks are hidden already, so a refusal here is the view of
                // the MCP deployment.
                DeploymentError::Unauthorized(error) if refused_check(&error).is_some() => {
                    McpDeploymentError::McpDeploymentByDomainNotFound(domain.clone())
                }
                other => deployment_error(other),
            })?;

        let mcp_deployment: McpDeployment = record
            .ok_or(McpDeploymentError::McpDeploymentByDomainNotFound(
                domain.clone(),
            ))?
            .try_into()?;

        Ok(mcp_deployment)
    }

    pub async fn list_in_deployment(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<Vec<McpDeployment>, McpDeploymentError> {
        let (_, environment) = self
            .deployment_service
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                true,
                list_mcp_deployments,
                |_| vec![],
            )
            .await
            .map_err(deployment_error)?;

        let mcp_deployments: Vec<McpDeployment> = self
            .mcp_deployment_repo
            .list_by_deployment(environment_id.0, deployment_revision.into())
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<Vec<_>, _>>()?;

        self.visible(&environment, mcp_deployments, auth).await
    }

    /// The deployments of a listing in `environment` that the caller may view. Each one that the
    /// listing hands out gets its own view decision on its domain; one that the caller may not
    /// view is left out without a record or a metric.
    async fn visible(
        &self,
        environment: &Environment,
        mcp_deployments: Vec<McpDeployment>,
        auth: &AuthCtx,
    ) -> Result<Vec<McpDeployment>, McpDeploymentError> {
        let listing = list_mcp_deployments(environment);
        let mut visible = Vec::with_capacity(mcp_deployments.len());
        for mcp_deployment in mcp_deployments {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row_with_resource(
                    environment_target_of(environment),
                    Resource::Name(mcp_deployment.domain.0.clone()),
                )
            });
            let view = mcp_deployment_check(
                environment_owner(environment),
                Some(&mcp_deployment.domain),
                EnvironmentMcpDeploymentVerb::View,
            );
            if self.decisions.decide_row(auth, row, view).await? {
                visible.push(mcp_deployment);
            }
        }
        Ok(visible)
    }
}

/// The decision's operation for listing the MCP deployments of `environment`.
fn list_mcp_deployments(environment: &Environment) -> Result<Operation, OperationShapeError> {
    Operation::single(
        CatalogOperation::ListMcpDeployments,
        Resource::All,
        environment_target_of(environment),
    )
}

/// The error of a deployment read as the MCP deployment's.
fn deployment_error(error: DeploymentError) -> McpDeploymentError {
    match error {
        DeploymentError::ParentEnvironmentNotFound(environment_id) => {
            McpDeploymentError::ParentEnvironmentNotFound(environment_id)
        }
        DeploymentError::DeploymentNotFound(deployment_revision) => {
            McpDeploymentError::DeploymentRevisionNotFound(deployment_revision)
        }
        DeploymentError::Unauthorized(error) => McpDeploymentError::Unauthorized(error),
        other => other.into(),
    }
}

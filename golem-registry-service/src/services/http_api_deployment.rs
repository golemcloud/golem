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
use crate::repo::model::http_api_deployment::{
    HttpApiDeploymentAuthExtRevisionRecord, HttpApiDeploymentRepoError,
    HttpApiDeploymentRevisionRecord,
};
use crate::services::decision::{Decisions, environment_target_of, hide_refusal, refused_check};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{
    CatalogOperation, EnvironmentTarget, HttpApiDeploymentTarget, Operation, OperationShapeError,
    Resource, Target,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentDomainRegistrationVerb,
    EnvironmentHttpApiDeploymentResourcePattern, EnvironmentHttpApiDeploymentVerb,
    PermissionTarget,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::http_api_deployment::{
    HttpApiDeployment, HttpApiDeploymentCreation, HttpApiDeploymentId, HttpApiDeploymentRevision,
    HttpApiDeploymentUpdate,
};
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::repo::RepoError;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum HttpApiDeploymentError {
    #[error("Environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Http api deployment for id {0} not found")]
    HttpApiDeploymentNotFound(HttpApiDeploymentId),
    #[error("Http api deployment for domain {0} not found")]
    HttpApiDeploymentByDomainNotFound(Domain),
    #[error("Deployment revision {0} does not exist")]
    DeploymentRevisionNotFound(DeploymentRevision),
    #[error("Http api deployment for domain {0} already exists in this environment")]
    HttpApiDeploymentForDomainAlreadyExists(Domain),
    #[error("Domain {0} is not registered")]
    DomainNotRegistered(Domain),
    #[error(
        "Domain {0} already has an MCP deployment; a domain may hold an HTTP API deployment or an MCP deployment, not both"
    )]
    DomainHasMcpDeployment(Domain),
    #[error(
        "Domain {domain} cannot be used for an HTTP API deployment. Only {direct_only_fragment}subdomains of {available_domain} may be used.",
        direct_only_fragment = if !allow_arbitrary_subdomains { "direct " } else { "" }
    )]
    DomainNotValidForHttpApi {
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

/// Today's check of `verb` on the HTTP API deployment of `domain` in the environment of `owner`.
pub(super) fn http_api_deployment_check(
    owner: EnvironmentOwnerPattern,
    domain: Option<&Domain>,
    verb: EnvironmentHttpApiDeploymentVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentHttpApiDeployment(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: domain
            .map(
                |domain| EnvironmentHttpApiDeploymentResourcePattern::DomainPath {
                    domain: domain.0.clone(),
                    path_glob: "/**".to_string(),
                },
            )
            .unwrap_or(EnvironmentHttpApiDeploymentResourcePattern::Any),
    })
}

/// The target of a part with `resource` on the HTTP API deployment of `record`. A part on one
/// revision names the deployment by its ID, so that the same revision of two deployments gives
/// two targets. Every other part names the deployment's domain as its resource, in the
/// environment.
fn target_of_record(
    record: &HttpApiDeploymentAuthExtRevisionRecord,
    resource: &Resource,
) -> Target {
    let environment = EnvironmentTarget {
        account_id: AccountId(record.owner_account_id),
        application_id: ApplicationId(record.application_id),
        environment_id: EnvironmentId(record.deployment.environment_id),
    };
    match resource {
        Resource::Revision(_) => Target::HttpApiDeployment(HttpApiDeploymentTarget {
            environment,
            http_api_deployment_id: HttpApiDeploymentId(
                record.deployment.revision.http_api_deployment_id,
            ),
            domain: Domain(record.deployment.domain.clone()),
        }),
        _ => Target::Environment(environment),
    }
}

fn environment_owner_from_deployment(
    deployment: &HttpApiDeploymentAuthExtRevisionRecord,
) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: AccountEmail::new(deployment.owner_account_email.clone()),
        application: ApplicationName(deployment.application_name.clone()),
        environment: EnvironmentName(deployment.environment_name.clone()),
    }
}

impl SafeDisplay for HttpApiDeploymentError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::DeploymentRevisionNotFound(_) => self.to_string(),
            Self::HttpApiDeploymentNotFound(_) => self.to_string(),
            Self::HttpApiDeploymentByDomainNotFound(_) => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::HttpApiDeploymentForDomainAlreadyExists(_) => self.to_string(),
            Self::DomainNotRegistered(_) => self.to_string(),
            Self::DomainHasMcpDeployment(_) => self.to_string(),
            Self::DomainNotValidForHttpApi { .. } => self.to_string(),
            Self::ConcurrentUpdate => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    HttpApiDeploymentError,
    HttpApiDeploymentRepoError,
    RepoError,
    EnvironmentError,
    DeploymentError,
    DomainRegistrationError,
);

pub struct HttpApiDeploymentService {
    http_api_deployment_repo: Arc<dyn HttpApiDeploymentRepo>,
    mcp_deployment_repo: Arc<dyn McpDeploymentRepo>,
    environment_service: Arc<EnvironmentService>,
    deployment_service: Arc<DeploymentService>,
    domain_registration_service: Arc<DomainRegistrationService>,
    decisions: Decisions,
}

impl HttpApiDeploymentService {
    pub fn new(
        http_api_deployment_repo: Arc<dyn HttpApiDeploymentRepo>,
        mcp_deployment_repo: Arc<dyn McpDeploymentRepo>,
        environment_service: Arc<EnvironmentService>,
        deployment_service: Arc<DeploymentService>,
        domain_registration_service: Arc<DomainRegistrationService>,
        decisions: Decisions,
    ) -> Self {
        Self {
            http_api_deployment_repo,
            mcp_deployment_repo,
            environment_service,
            deployment_service,
            domain_registration_service,
            decisions,
        }
    }

    /// The environment `environment_id`, without an access check, as the parent of an HTTP API
    /// deployment: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, HttpApiDeploymentError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(id) => {
                    HttpApiDeploymentError::ParentEnvironmentNotFound(id)
                }
                other => other.into(),
            })
    }

    /// Decides `operation` with `resource` on the HTTP API deployment of `record`: today's view
    /// check of the deployment, whose refusal is "HTTP API deployment not found", then today's
    /// check of `verb`, whose refusal keeps its error.
    async fn decide_on_record(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        resource: Resource,
        record: &HttpApiDeploymentAuthExtRevisionRecord,
        verb: Option<EnvironmentHttpApiDeploymentVerb>,
        http_api_deployment_id: HttpApiDeploymentId,
    ) -> Result<(), HttpApiDeploymentError> {
        let owner = environment_owner_from_deployment(record);
        let domain = Domain(record.deployment.domain.clone());
        let view = http_api_deployment_check(
            owner.clone(),
            Some(&domain),
            EnvironmentHttpApiDeploymentVerb::View,
        );
        let checks = std::iter::once(view.clone())
            .chain(verb.map(|verb| http_api_deployment_check(owner, Some(&domain), verb)))
            .collect();
        let target = target_of_record(record, &resource);
        self.decisions
            .decide_checks(auth, Operation::single(operation, resource, target), checks)
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    HttpApiDeploymentError::HttpApiDeploymentNotFound(http_api_deployment_id)
                })
            })?;
        Ok(())
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: HttpApiDeploymentCreation,
        auth: &AuthCtx,
    ) -> Result<HttpApiDeployment, HttpApiDeploymentError> {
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
                    CatalogOperation::CreateHttpApiDeployment,
                    Resource::Name(data.domain.0.clone()),
                    environment_target_of(&environment),
                ),
                vec![
                    environment_view.clone(),
                    http_api_deployment_check(
                        environment_owner(&environment),
                        Some(&data.domain),
                        EnvironmentHttpApiDeploymentVerb::Create,
                    ),
                    registration_view.clone(),
                ],
            )
            .await
            .map_err(|error| match refused_check(&error) {
                Some(check) if *check == environment_view => {
                    HttpApiDeploymentError::ParentEnvironmentNotFound(environment_id)
                }
                Some(check) if *check == registration_view => {
                    HttpApiDeploymentError::DomainNotRegistered(data.domain.clone())
                }
                _ => error.into(),
            })?;

        self.domain_registration_service
            .get_in_environment_unchecked(environment_id, &data.domain)
            .await
            .map_err(|err| match err {
                DomainRegistrationError::DomainRegistrationByDomainNotFound(domain) => {
                    HttpApiDeploymentError::DomainNotRegistered(domain)
                }
                other => other.into(),
            })?;

        self.domain_registration_service
            .validate_domain_for_http_api(&data.domain)
            .map_err(|err| match err {
                DomainRegistrationError::DomainNotValidForHttpApi {
                    domain,
                    available_domain,
                    allow_arbitrary_subdomains,
                } => HttpApiDeploymentError::DomainNotValidForHttpApi {
                    domain,
                    available_domain,
                    allow_arbitrary_subdomains,
                },
                other => other.into(),
            })?;

        if self
            .mcp_deployment_repo
            .get_staged_by_domain(environment_id.0, &data.domain.0)
            .await?
            .is_some()
        {
            return Err(HttpApiDeploymentError::DomainHasMcpDeployment(data.domain));
        }

        let id = HttpApiDeploymentId::new();
        let record = HttpApiDeploymentRevisionRecord::creation(
            id,
            data.scheme,
            HttpApiDeploymentCreation::normalize_webhooks_prefix(data.webhooks_prefix),
            HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix(
                data.openapi_endpoint_prefix,
            ),
            data.agents,
            auth.actor_account_id(),
        )?;

        let stored_http_api_deployment: HttpApiDeployment = self
            .http_api_deployment_repo
            .create(environment_id.0, &data.domain.0, record)
            .await
            .map_err(|err| match err {
                HttpApiDeploymentRepoError::ConcurrentModification => {
                    HttpApiDeploymentError::ConcurrentUpdate
                }
                HttpApiDeploymentRepoError::ApiDeploymentViolatesUniqueness => {
                    HttpApiDeploymentError::HttpApiDeploymentForDomainAlreadyExists(data.domain)
                }
                other => other.into(),
            })?
            .try_into()?;

        Ok(stored_http_api_deployment)
    }

    pub async fn update(
        &self,
        http_api_deployment_id: HttpApiDeploymentId,
        update: HttpApiDeploymentUpdate,
        auth: &AuthCtx,
    ) -> Result<HttpApiDeployment, HttpApiDeploymentError> {
        let deployment_record = self
            .http_api_deployment_repo
            .get_staged_by_id(http_api_deployment_id.0)
            .await?
            .ok_or(HttpApiDeploymentError::HttpApiDeploymentNotFound(
                http_api_deployment_id,
            ))?;

        self.decide_on_record(
            auth,
            CatalogOperation::UpdateHttpApiDeployment,
            Resource::Name(deployment_record.deployment.domain.clone()),
            &deployment_record,
            Some(EnvironmentHttpApiDeploymentVerb::Update),
            http_api_deployment_id,
        )
        .await?;

        let mut http_api_deployment: HttpApiDeployment = deployment_record.deployment.try_into()?;

        if update.current_revision != http_api_deployment.revision {
            Err(HttpApiDeploymentError::ConcurrentUpdate)?
        };

        http_api_deployment.revision = http_api_deployment.revision.next()?;
        if let Some(scheme) = update.scheme {
            http_api_deployment.scheme = scheme;
        }
        if let Some(webhooks_url) = update.webhook_prefix {
            http_api_deployment.webhooks_prefix =
                HttpApiDeploymentCreation::normalize_webhooks_prefix(webhooks_url);
        };
        if let Some(openapi_endpoint) = update.openapi_endpoint_prefix {
            http_api_deployment.openapi_endpoint_prefix =
                HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix(openapi_endpoint);
        };
        if let Some(api_definitions) = update.agents {
            http_api_deployment.agents = api_definitions;
        };

        let record = HttpApiDeploymentRevisionRecord::from_model(
            http_api_deployment,
            DeletableRevisionAuditFields::new(auth.actor_account_id().0),
        )?;

        let stored_http_api_deployment: HttpApiDeployment = self
            .http_api_deployment_repo
            .update(record)
            .await
            .map_err(|err| match err {
                HttpApiDeploymentRepoError::ConcurrentModification => {
                    HttpApiDeploymentError::ConcurrentUpdate
                }
                other => other.into(),
            })?
            .try_into()?;

        Ok(stored_http_api_deployment)
    }

    pub async fn delete(
        &self,
        http_api_deployment_id: HttpApiDeploymentId,
        current_revision: HttpApiDeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<(), HttpApiDeploymentError> {
        let deployment_record = self
            .http_api_deployment_repo
            .get_staged_by_id(http_api_deployment_id.0)
            .await?
            .ok_or(HttpApiDeploymentError::HttpApiDeploymentNotFound(
                http_api_deployment_id,
            ))?;

        self.decide_on_record(
            auth,
            CatalogOperation::DeleteHttpApiDeployment,
            Resource::Name(deployment_record.deployment.domain.clone()),
            &deployment_record,
            Some(EnvironmentHttpApiDeploymentVerb::Delete),
            http_api_deployment_id,
        )
        .await?;

        let http_api_deployment: HttpApiDeployment = deployment_record.deployment.try_into()?;

        if current_revision != http_api_deployment.revision {
            Err(HttpApiDeploymentError::ConcurrentUpdate)?
        };

        self.http_api_deployment_repo
            .delete(
                auth.actor_account_id().0,
                http_api_deployment_id.0,
                current_revision.next()?.into(),
            )
            .await
            .map_err(|err| match err {
                HttpApiDeploymentRepoError::ConcurrentModification => {
                    HttpApiDeploymentError::ConcurrentUpdate
                }
                other => other.into(),
            })?;

        Ok(())
    }

    pub async fn get_revision(
        &self,
        http_api_deployment_id: HttpApiDeploymentId,
        revision: HttpApiDeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<HttpApiDeployment, HttpApiDeploymentError> {
        let deployment_record = self
            .http_api_deployment_repo
            .get_by_id_and_revision(http_api_deployment_id.0, revision.into())
            .await?
            .filter(|record| !record.deployment.revision.audit.deleted)
            .ok_or(HttpApiDeploymentError::HttpApiDeploymentNotFound(
                http_api_deployment_id,
            ))?;

        self.decide_on_record(
            auth,
            CatalogOperation::ViewHttpApiDeploymentRevision,
            Resource::Revision(revision.get()),
            &deployment_record,
            None,
            http_api_deployment_id,
        )
        .await?;

        Ok(deployment_record.deployment.try_into()?)
    }

    pub async fn list_staged(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<HttpApiDeployment>, HttpApiDeploymentError> {
        let environment = self.parent_environment(environment_id).await?;
        let view = environment_view_check(&environment);
        self.decisions
            .decide(auth, list_http_api_deployments(&environment), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    HttpApiDeploymentError::ParentEnvironmentNotFound(environment_id)
                })
            })?;

        self.list_staged_for_environment(&environment, auth).await
    }

    pub async fn list_staged_for_environment(
        &self,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<Vec<HttpApiDeployment>, HttpApiDeploymentError> {
        let http_api_deployments: Vec<HttpApiDeployment> = self
            .http_api_deployment_repo
            .list_staged(environment.id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<Vec<_>, _>>()?;

        self.visible(environment, http_api_deployments, auth).await
    }

    pub async fn list_in_deployment(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<Vec<HttpApiDeployment>, HttpApiDeploymentError> {
        let (_, environment) = self
            .deployment_service
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                true,
                list_http_api_deployments,
                |_| vec![],
            )
            .await
            .map_err(deployment_error)?;

        let http_api_deployments: Vec<HttpApiDeployment> = self
            .http_api_deployment_repo
            .list_by_deployment(environment_id.0, deployment_revision.into())
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<Vec<_>, _>>()?;

        self.visible(&environment, http_api_deployments, auth).await
    }

    /// The deployments of a listing in `environment` that the caller may view. Each one that the
    /// listing hands out gets its own view decision on its domain; one that the caller may not
    /// view is left out without a record or a metric.
    async fn visible(
        &self,
        environment: &Environment,
        http_api_deployments: Vec<HttpApiDeployment>,
        auth: &AuthCtx,
    ) -> Result<Vec<HttpApiDeployment>, HttpApiDeploymentError> {
        let listing = list_http_api_deployments(environment);
        let mut visible = Vec::with_capacity(http_api_deployments.len());
        for http_api_deployment in http_api_deployments {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row_with_resource(
                    environment_target_of(environment),
                    Resource::Name(http_api_deployment.domain.0.clone()),
                )
            });
            let view = http_api_deployment_check(
                environment_owner(environment),
                Some(&http_api_deployment.domain),
                EnvironmentHttpApiDeploymentVerb::View,
            );
            if self.decisions.decide_row(auth, row, view).await? {
                visible.push(http_api_deployment);
            }
        }
        Ok(visible)
    }

    pub async fn get_staged(
        &self,
        http_api_deployment_id: HttpApiDeploymentId,
        auth: &AuthCtx,
    ) -> Result<HttpApiDeployment, HttpApiDeploymentError> {
        let deployment_record = self
            .http_api_deployment_repo
            .get_staged_by_id(http_api_deployment_id.0)
            .await?
            .ok_or(HttpApiDeploymentError::HttpApiDeploymentNotFound(
                http_api_deployment_id,
            ))?;

        self.decide_on_record(
            auth,
            CatalogOperation::ViewHttpApiDeployment,
            Resource::Name(deployment_record.deployment.domain.clone()),
            &deployment_record,
            None,
            http_api_deployment_id,
        )
        .await?;

        Ok(deployment_record.deployment.try_into()?)
    }

    pub async fn get_staged_by_domain(
        &self,
        environment_id: EnvironmentId,
        domain: &Domain,
        auth: &AuthCtx,
    ) -> Result<HttpApiDeployment, HttpApiDeploymentError> {
        let environment = self.parent_environment(environment_id).await?;
        let record = self
            .http_api_deployment_repo
            .get_staged_by_domain(environment_id.0, &domain.0)
            .await?;
        let environment_view = environment_view_check(&environment);
        let view = http_api_deployment_check(
            environment_owner(&environment),
            Some(domain),
            EnvironmentHttpApiDeploymentVerb::View,
        );
        self.decisions
            .for_target(record.is_some())
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::ViewHttpApiDeployment,
                    Resource::Name(domain.0.clone()),
                    environment_target_of(&environment),
                ),
                vec![environment_view.clone(), view.clone()],
            )
            .await
            .map_err(|error| match refused_check(&error) {
                Some(check) if *check == environment_view => {
                    HttpApiDeploymentError::ParentEnvironmentNotFound(environment_id)
                }
                Some(check) if *check == view => {
                    HttpApiDeploymentError::HttpApiDeploymentByDomainNotFound(domain.clone())
                }
                _ => error.into(),
            })?;

        let http_api_deployment: HttpApiDeployment = record
            .ok_or(HttpApiDeploymentError::HttpApiDeploymentByDomainNotFound(
                domain.clone(),
            ))?
            .try_into()?;

        Ok(http_api_deployment)
    }

    pub async fn get_in_deployment_by_domain(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        domain: &Domain,
        auth: &AuthCtx,
    ) -> Result<HttpApiDeployment, HttpApiDeploymentError> {
        let record = self
            .http_api_deployment_repo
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
                        CatalogOperation::ViewHttpApiDeployment,
                        Resource::Name(domain.0.clone()),
                        environment_target_of(environment),
                    )
                },
                |environment| {
                    vec![http_api_deployment_check(
                        environment_owner(environment),
                        Some(domain),
                        EnvironmentHttpApiDeploymentVerb::View,
                    )]
                },
            )
            .await
            .map_err(|err| match err {
                // The deployment's own checks are hidden already, so a refusal here is the view of
                // the HTTP API deployment.
                DeploymentError::Unauthorized(error) if refused_check(&error).is_some() => {
                    HttpApiDeploymentError::HttpApiDeploymentByDomainNotFound(domain.clone())
                }
                other => deployment_error(other),
            })?;

        let http_api_deployment: HttpApiDeployment = record
            .ok_or(HttpApiDeploymentError::HttpApiDeploymentByDomainNotFound(
                domain.clone(),
            ))?
            .try_into()?;

        Ok(http_api_deployment)
    }
}

/// The decision's operation for listing the HTTP API deployments of `environment`.
fn list_http_api_deployments(environment: &Environment) -> Result<Operation, OperationShapeError> {
    Operation::single(
        CatalogOperation::ListHttpApiDeployments,
        Resource::All,
        environment_target_of(environment),
    )
}

/// The error of a deployment read as the HTTP API deployment's.
fn deployment_error(error: DeploymentError) -> HttpApiDeploymentError {
    match error {
        DeploymentError::ParentEnvironmentNotFound(environment_id) => {
            HttpApiDeploymentError::ParentEnvironmentNotFound(environment_id)
        }
        DeploymentError::DeploymentNotFound(deployment_revision) => {
            HttpApiDeploymentError::DeploymentRevisionNotFound(deployment_revision)
        }
        DeploymentError::Unauthorized(error) => HttpApiDeploymentError::Unauthorized(error),
        other => other.into(),
    }
}

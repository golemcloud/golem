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

use super::domain_registration::environment_owner;
use super::environment::{EnvironmentError, EnvironmentService, environment_view_check};
use crate::model::api_definition::BoundCompiledRoute;
use crate::model::security_scheme::SecurityScheme;
use crate::repo::deployment::DeploymentRepo;
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::model::security_scheme::{
    SecuritySchemeAuthExtRevisionRecord, SecuritySchemeRepoError, SecuritySchemeRevisionRecord,
};
use crate::repo::security_scheme::SecuritySchemeRepo;
use crate::services::decision::{
    Decisions, environment_target, environment_target_of, hide_refusal,
};
use crate::services::registry_change_notifier::{
    RegistryChangeNotifier, RequiresNotificationSignalExt,
};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{CatalogOperation, Operation, OperationShapeError, Resource};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentSecuritySchemeName, EnvironmentSecuritySchemeResourcePattern,
    EnvironmentSecuritySchemeVerb, PermissionTarget,
};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::security_scheme::{
    AuthorizationCodePkceConfig, SecuritySchemeCreation, SecuritySchemeId, SecuritySchemeLogin,
    SecuritySchemeName, SecuritySchemeRevision, SecuritySchemeUpdate,
};
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use openidconnect::{ClientId, ClientSecret, RedirectUrl, Scope};
use std::fmt::Debug;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum SecuritySchemeError {
    #[error("There is already a scheme with name {0}")]
    SecuritySchemeWithNameAlreadyExists(SecuritySchemeName),
    #[error("Invalid redirect url provided")]
    InvalidRedirectUrl,
    #[error("Invalid login configuration: {0}")]
    InvalidLoginConfiguration(String),
    #[error("Invalid custom provider issuer URL: {0}")]
    InvalidCustomProviderIssuerUrl(String),
    #[error("Environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Security scheme {0} not found")]
    SecuritySchemeNotFound(SecuritySchemeId),
    #[error("Security scheme for name {0} not found in environment")]
    SecuritySchemeForNameNotFound(SecuritySchemeName),
    #[error("Concurrent update attempt")]
    ConcurrentUpdateAttempt,
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

/// Today's check of `verb` on the security scheme `name` in the environment of `owner`.
pub(super) fn security_scheme_check(
    owner: EnvironmentOwnerPattern,
    name: &SecuritySchemeName,
    verb: EnvironmentSecuritySchemeVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentSecurityScheme(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: EnvironmentSecuritySchemeResourcePattern::Name(EnvironmentSecuritySchemeName(
            name.0.clone(),
        )),
    })
}

/// The decision's operation for listing the security schemes of `environment`.
fn list_security_schemes(environment: &Environment) -> Result<Operation, OperationShapeError> {
    Operation::single(
        CatalogOperation::ListSecuritySchemes,
        Resource::All,
        environment_target_of(environment),
    )
}

fn environment_owner_from_security_scheme(
    security_scheme: &SecuritySchemeAuthExtRevisionRecord,
) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: AccountEmail::new(security_scheme.owner_account_email.clone()),
        application: ApplicationName(security_scheme.application_name.clone()),
        environment: EnvironmentName(security_scheme.environment_name.clone()),
    }
}

impl SafeDisplay for SecuritySchemeError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::InvalidRedirectUrl => self.to_string(),
            Self::InvalidLoginConfiguration(_) => self.to_string(),
            Self::InvalidCustomProviderIssuerUrl(_) => self.to_string(),
            Self::SecuritySchemeWithNameAlreadyExists(_) => self.to_string(),
            Self::SecuritySchemeForNameNotFound(_) => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::SecuritySchemeNotFound(_) => self.to_string(),
            Self::ConcurrentUpdateAttempt => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    SecuritySchemeError,
    SecuritySchemeRepoError,
    EnvironmentError
);

pub struct SecuritySchemeService {
    security_scheme_repo: Arc<dyn SecuritySchemeRepo>,
    deployment_repo: Arc<dyn DeploymentRepo>,
    environment_service: Arc<EnvironmentService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    strict_issuer_url_validation: bool,
    decisions: Decisions,
}

impl SecuritySchemeService {
    pub fn new(
        security_scheme_repo: Arc<dyn SecuritySchemeRepo>,
        deployment_repo: Arc<dyn DeploymentRepo>,
        environment_service: Arc<EnvironmentService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        strict_issuer_url_validation: bool,
        decisions: Decisions,
    ) -> Self {
        Self {
            security_scheme_repo,
            deployment_repo,
            environment_service,
            registry_change_notifier,
            strict_issuer_url_validation,
            decisions,
        }
    }

    /// The environment `environment_id`, without an access check, as the parent of a security
    /// scheme: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, SecuritySchemeError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    SecuritySchemeError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: SecuritySchemeCreation,
        auth: &AuthCtx,
    ) -> Result<SecurityScheme, SecuritySchemeError> {
        let (http_routing_epoch, environment) =
            crate::services::capture_http_routing_epoch_before_snapshot(
                async {
                    self.deployment_repo
                        .get_http_routing_epoch_if_exists(environment_id.0)
                        .await
                        .map_err(anyhow::Error::from)
                        .map_err(SecuritySchemeError::from)
                },
                || self.parent_environment(environment_id),
            )
            .await?;
        let http_routing_epoch = http_routing_epoch.ok_or(
            SecuritySchemeError::ParentEnvironmentNotFound(environment_id),
        )?;

        self.decisions
            .decide_in_environment(
                auth,
                CatalogOperation::CreateSecurityScheme,
                Resource::Name(data.name.0.clone()),
                &environment,
                vec![security_scheme_check(
                    environment_owner(&environment),
                    &data.name,
                    EnvironmentSecuritySchemeVerb::Create,
                )],
                || SecuritySchemeError::ParentEnvironmentNotFound(environment_id),
            )
            .await?;

        if self.strict_issuer_url_validation {
            data.provider_type
                .validate_issuer_url_strict()
                .map_err(SecuritySchemeError::InvalidCustomProviderIssuerUrl)?;
        }
        validate_callback_url(&data.redirect_url)?;
        validate_login(&data.login)?;

        let id = SecuritySchemeId::new();

        let redirect_url: RedirectUrl = RedirectUrl::new(data.redirect_url)
            .map_err(|_| SecuritySchemeError::InvalidRedirectUrl)?;
        let scopes: Vec<Scope> = data.scopes.into_iter().map(Scope::new).collect();
        let security_scheme = SecurityScheme {
            id,
            revision: SecuritySchemeRevision::INITIAL,
            name: data.name.clone(),
            environment_id,
            provider_type: data.provider_type,
            client_id: ClientId::new(data.client_id),
            client_secret: ClientSecret::new(data.client_secret),
            redirect_url,
            scopes,
            login: data.login,
        };
        self.validate_current_deployment(&security_scheme, false)
            .await?;
        let record = SecuritySchemeRevisionRecord::from_model(
            security_scheme,
            DeletableRevisionAuditFields::new(auth.actor_account_id().0),
        );

        let result = self
            .security_scheme_repo
            .create(
                environment_id.0,
                http_routing_epoch,
                data.name.0.clone(),
                record,
            )
            .await;

        match result {
            Ok(record) => Ok(record
                .signal_new_events_available(&self.registry_change_notifier)
                .try_into()?),
            Err(SecuritySchemeRepoError::SecuritySchemeViolatesUniqueness) => Err(
                SecuritySchemeError::SecuritySchemeWithNameAlreadyExists(data.name),
            ),
            Err(SecuritySchemeRepoError::ConcurrentModification) => {
                Err(SecuritySchemeError::ConcurrentUpdateAttempt)
            }
            Err(other) => Err(other.into()),
        }
    }

    pub async fn update(
        &self,
        security_scheme_id: SecuritySchemeId,
        update: SecuritySchemeUpdate,
        auth: &AuthCtx,
    ) -> Result<SecurityScheme, SecuritySchemeError> {
        let (http_routing_epoch, record) =
            crate::services::capture_http_routing_epoch_before_snapshot(
                async {
                    self.security_scheme_repo
                        .get_http_routing_epoch_for_scheme(security_scheme_id.0)
                        .await
                        .map_err(SecuritySchemeError::from)
                },
                || self.get_record(security_scheme_id),
            )
            .await?;
        let http_routing_epoch = http_routing_epoch.ok_or(
            SecuritySchemeError::SecuritySchemeNotFound(security_scheme_id),
        )?;

        self.decide_on_record(
            auth,
            CatalogOperation::UpdateSecurityScheme,
            &record,
            Some(EnvironmentSecuritySchemeVerb::Update),
            security_scheme_id,
        )
        .await?;
        let mut security_scheme: SecurityScheme = record.security_scheme.try_into()?;

        if update.current_revision != security_scheme.revision {
            return Err(SecuritySchemeError::ConcurrentUpdateAttempt);
        };

        security_scheme.revision = security_scheme.revision.next()?;
        if let Some(ref provider_type) = update.provider_type
            && self.strict_issuer_url_validation
        {
            provider_type
                .validate_issuer_url_strict()
                .map_err(SecuritySchemeError::InvalidCustomProviderIssuerUrl)?;
        }
        if let Some(provider_type) = update.provider_type {
            security_scheme.provider_type = provider_type;
        };
        if let Some(client_id) = update.client_id {
            security_scheme.client_id = ClientId::new(client_id);
        };
        if let Some(client_secret) = update.client_secret {
            security_scheme.client_secret = ClientSecret::new(client_secret);
        };
        if let Some(redirect_url) = update.redirect_url {
            validate_callback_url(&redirect_url)?;
            let redirect_url: RedirectUrl = RedirectUrl::new(redirect_url)
                .map_err(|_| SecuritySchemeError::InvalidRedirectUrl)?;
            security_scheme.redirect_url = redirect_url;
        };
        if let Some(scopes) = update.scopes {
            let scopes: Vec<Scope> = scopes.into_iter().map(Scope::new).collect();
            security_scheme.scopes = scopes;
        };
        if let Some(login) = update.login {
            validate_login(&login)?;
            security_scheme.login = login;
        }

        self.validate_current_deployment(&security_scheme, false)
            .await?;

        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);

        let environment_id = security_scheme.environment_id;

        let result = self
            .security_scheme_repo
            .update(
                environment_id.0,
                http_routing_epoch,
                SecuritySchemeRevisionRecord::from_model(security_scheme, audit),
            )
            .await;

        match result {
            Ok(record) => Ok(record
                .signal_new_events_available(&self.registry_change_notifier)
                .try_into()?),
            Err(SecuritySchemeRepoError::ConcurrentModification) => {
                Err(SecuritySchemeError::ConcurrentUpdateAttempt)
            }
            Err(other) => Err(other.into()),
        }
    }

    pub async fn delete(
        &self,
        security_scheme_id: SecuritySchemeId,
        current_revision: SecuritySchemeRevision,
        auth: &AuthCtx,
    ) -> Result<SecurityScheme, SecuritySchemeError> {
        let (http_routing_epoch, record) =
            crate::services::capture_http_routing_epoch_before_snapshot(
                async {
                    self.security_scheme_repo
                        .get_http_routing_epoch_for_scheme(security_scheme_id.0)
                        .await
                        .map_err(SecuritySchemeError::from)
                },
                || self.get_record(security_scheme_id),
            )
            .await?;
        let http_routing_epoch = http_routing_epoch.ok_or(
            SecuritySchemeError::SecuritySchemeNotFound(security_scheme_id),
        )?;

        self.decide_on_record(
            auth,
            CatalogOperation::DeleteSecurityScheme,
            &record,
            Some(EnvironmentSecuritySchemeVerb::Delete),
            security_scheme_id,
        )
        .await?;
        let mut security_scheme: SecurityScheme = record.security_scheme.try_into()?;

        if current_revision != security_scheme.revision {
            return Err(SecuritySchemeError::ConcurrentUpdateAttempt);
        };

        security_scheme.revision = security_scheme.revision.next()?;

        let environment_id = security_scheme.environment_id;

        self.validate_current_deployment(&security_scheme, true)
            .await?;

        let audit = DeletableRevisionAuditFields::deletion(auth.actor_account_id().0);

        let result = self
            .security_scheme_repo
            .delete(
                environment_id.0,
                http_routing_epoch,
                SecuritySchemeRevisionRecord::from_model(security_scheme, audit),
            )
            .await;

        match result {
            Ok(record) => Ok(record
                .signal_new_events_available(&self.registry_change_notifier)
                .try_into()?),
            Err(SecuritySchemeRepoError::ConcurrentModification) => {
                Err(SecuritySchemeError::ConcurrentUpdateAttempt)
            }
            Err(other) => Err(other.into()),
        }
    }

    pub async fn get(
        &self,
        security_scheme_id: SecuritySchemeId,
        auth: &AuthCtx,
    ) -> Result<SecurityScheme, SecuritySchemeError> {
        let record = self.get_record(security_scheme_id).await?;
        self.decide_on_record(
            auth,
            CatalogOperation::ViewSecurityScheme,
            &record,
            None,
            security_scheme_id,
        )
        .await?;
        Ok(record.security_scheme.try_into()?)
    }

    pub async fn get_security_schemes_in_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<SecurityScheme>, SecuritySchemeError> {
        let environment = self.parent_environment(environment_id).await?;
        let view = environment_view_check(&environment);
        self.decisions
            .decide(auth, list_security_schemes(&environment), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    SecuritySchemeError::ParentEnvironmentNotFound(environment_id)
                })
            })?;

        let security_schemes: Vec<SecurityScheme> = self
            .security_scheme_repo
            .get_for_environment(environment_id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<_, _>>()?;

        // Each security scheme that the listing hands out gets its own view decision on its
        // name; one that the caller may not view is left out without a record or a metric.
        let listing = list_security_schemes(&environment);
        let mut visible = Vec::with_capacity(security_schemes.len());
        for security_scheme in security_schemes {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row_with_resource(
                    environment_target_of(&environment),
                    Resource::Name(security_scheme.name.0.clone()),
                )
            });
            let view = security_scheme_check(
                environment_owner(&environment),
                &security_scheme.name,
                EnvironmentSecuritySchemeVerb::View,
            );
            if self.decisions.decide_row(auth, row, view).await? {
                visible.push(security_scheme);
            }
        }
        Ok(visible)
    }

    pub async fn get_in_environment(
        &self,
        environment_id: EnvironmentId,
        name: &SecuritySchemeName,
        auth: &AuthCtx,
    ) -> Result<SecurityScheme, SecuritySchemeError> {
        // Today's code checks only the security scheme here, not the environment's view.
        let environment = self.parent_environment(environment_id).await?;
        let record = self
            .security_scheme_repo
            .get_for_environment_and_name(environment_id.0, &name.0)
            .await?;
        let view = security_scheme_check(
            environment_owner(&environment),
            name,
            EnvironmentSecuritySchemeVerb::View,
        );
        self.decisions
            .for_target(record.is_some())
            .decide(
                auth,
                Operation::single(
                    CatalogOperation::ViewSecurityScheme,
                    Resource::Name(name.0.clone()),
                    environment_target_of(&environment),
                ),
                view.clone(),
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    SecuritySchemeError::SecuritySchemeForNameNotFound(name.clone())
                })
            })?;

        let result = record
            .ok_or(SecuritySchemeError::SecuritySchemeForNameNotFound(
                name.clone(),
            ))?
            .try_into()?;

        Ok(result)
    }

    /// The security scheme `security_scheme_id` with its environment, without an access check.
    async fn get_record(
        &self,
        security_scheme_id: SecuritySchemeId,
    ) -> Result<SecuritySchemeAuthExtRevisionRecord, SecuritySchemeError> {
        self.security_scheme_repo
            .get_by_id(security_scheme_id.0)
            .await?
            .ok_or(SecuritySchemeError::SecuritySchemeNotFound(
                security_scheme_id,
            ))
    }

    /// Decides `operation` on the security scheme of `record`: today's view check, whose refusal
    /// is "security scheme not found", then today's check of `verb`, whose refusal keeps its
    /// error.
    async fn decide_on_record(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        record: &SecuritySchemeAuthExtRevisionRecord,
        verb: Option<EnvironmentSecuritySchemeVerb>,
        security_scheme_id: SecuritySchemeId,
    ) -> Result<(), SecuritySchemeError> {
        let owner = environment_owner_from_security_scheme(record);
        let name = SecuritySchemeName(record.security_scheme.name.clone());
        let view = security_scheme_check(owner.clone(), &name, EnvironmentSecuritySchemeVerb::View);
        let checks = std::iter::once(view.clone())
            .chain(verb.map(|verb| security_scheme_check(owner, &name, verb)))
            .collect();
        let target = environment_target(
            AccountId(record.owner_account_id),
            ApplicationId(record.application_id),
            EnvironmentId(record.security_scheme.environment_id),
        );
        self.decisions
            .decide_checks(
                auth,
                Operation::single(operation, Resource::Name(name.0), target),
                checks,
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    SecuritySchemeError::SecuritySchemeNotFound(security_scheme_id)
                })
            })?;
        Ok(())
    }

    async fn validate_current_deployment(
        &self,
        candidate: &SecurityScheme,
        deleting: bool,
    ) -> Result<(), SecuritySchemeError> {
        use crate::services::deployment::validate_final_http_api_router_for_origin;
        use golem_service_base::custom_api::{RouteBehaviour, SecuritySchemeDetails};
        use std::collections::HashMap;

        let Some(deployment) = self
            .deployment_repo
            .get_currently_deployed_revision(candidate.environment_id.0)
            .await
            .map_err(anyhow::Error::from)?
        else {
            return Ok(());
        };
        for domain in self
            .deployment_repo
            .list_domains_for_deployment(candidate.environment_id.0, deployment.revision_id)
            .await
            .map_err(anyhow::Error::from)?
        {
            let bound_routes: Vec<BoundCompiledRoute> = self
                .deployment_repo
                .list_compiled_routes_for_domain_and_deployment(
                    candidate.environment_id.0,
                    deployment.revision_id,
                    &domain,
                )
                .await
                .map_err(anyhow::Error::from)?
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()
                .map_err(anyhow::Error::from)?;
            let mut schemes = HashMap::new();
            let mut routes = Vec::with_capacity(bound_routes.len());
            for bound in bound_routes {
                if let Some(details) = bound.security_scheme {
                    schemes.insert(details.name.clone(), details);
                }
                routes.push(bound.route);
            }
            if !routes
                .iter()
                .any(|route| route.security_scheme().as_ref() == Some(&candidate.name))
            {
                continue;
            }
            if deleting {
                return Err(SecuritySchemeError::InvalidLoginConfiguration(
                    "security scheme is used by an active deployment".into(),
                ));
            }
            schemes.insert(
                candidate.name.clone(),
                SecuritySchemeDetails {
                    id: candidate.id,
                    revision: candidate.revision,
                    name: candidate.name.clone(),
                    provider_type: candidate.provider_type.clone(),
                    client_id: candidate.client_id.clone(),
                    client_secret: candidate.client_secret.clone(),
                    redirect_url: candidate.redirect_url.clone(),
                    scopes: candidate.scopes.clone(),
                    login: candidate.login.clone(),
                },
            );
            let Some(public_origin) = routes.iter().find_map(|route| match &route.behaviour {
                RouteBehaviour::OpenApiSpec(behavior) => Some(behavior.scheme.origin(
                    &golem_common::model::domain_registration::Domain(domain.clone()),
                )),
                _ => None,
            }) else {
                return Err(SecuritySchemeError::InternalError(anyhow::anyhow!(
                    "Active HTTP API deployment for {domain} has no OpenAPI route"
                )));
            };
            let mut errors = Vec::new();
            validate_final_http_api_router_for_origin(
                &golem_common::model::domain_registration::Domain(domain),
                &public_origin,
                &routes,
                &schemes,
                &mut errors,
            );
            if !errors.is_empty() {
                return Err(SecuritySchemeError::InvalidLoginConfiguration(format!(
                    "security scheme update conflicts with an active deployment: {errors:?}"
                )));
            }
        }
        Ok(())
    }
}

fn validate_callback_url(value: &str) -> Result<(), SecuritySchemeError> {
    let url = url::Url::parse(value).map_err(|_| SecuritySchemeError::InvalidRedirectUrl)?;
    if !is_https_or_loopback_http(&url)
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query_pairs().any(|(name, _)| {
            matches!(
                name.as_ref(),
                "code" | "state" | "error" | "error_description"
            )
        })
    {
        return Err(SecuritySchemeError::InvalidRedirectUrl);
    }
    Ok(())
}

fn validate_login(login: &SecuritySchemeLogin) -> Result<(), SecuritySchemeError> {
    let SecuritySchemeLogin::AuthorizationCodePkce(AuthorizationCodePkceConfig {
        redirect_uris,
        origins,
    }) = login
    else {
        return Ok(());
    };

    if redirect_uris.is_empty() {
        return invalid_login("at least one frontend redirect URI is required");
    }
    if origins.is_empty() {
        return invalid_login("at least one frontend origin is required");
    }
    if has_duplicates(redirect_uris) {
        return invalid_login("frontend redirect URIs must be unique");
    }
    if has_duplicates(origins) {
        return invalid_login("frontend origins must be unique");
    }

    let parsed_origins = origins
        .iter()
        .map(|value| {
            let url = url::Url::parse(value)
                .map_err(|_| "frontend origin must be an absolute URL".to_string())?;
            let canonical = url.origin().ascii_serialization();
            if !is_https_or_loopback_http(&url)
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
                || canonical != *value
            {
                return Err(
                    "frontend origin must be an exact HTTPS origin or loopback HTTP origin"
                        .to_string(),
                );
            }
            Ok(canonical)
        })
        .collect::<Result<std::collections::HashSet<_>, _>>()
        .map_err(SecuritySchemeError::InvalidLoginConfiguration)?;

    for value in redirect_uris {
        let url = url::Url::parse(value).map_err(|_| {
            SecuritySchemeError::InvalidLoginConfiguration(
                "frontend redirect URI must be an absolute URL".to_string(),
            )
        })?;
        if !is_https_or_loopback_http(&url)
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query_pairs().any(|(name, _)| {
                matches!(
                    name.as_ref(),
                    "code" | "error" | "error_description" | "state"
                )
            })
        {
            return invalid_login(
                "frontend redirect URI must be HTTPS (or loopback HTTP), without credentials, fragment, or OAuth response parameters",
            );
        }
        if !parsed_origins.contains(&url.origin().ascii_serialization()) {
            return invalid_login("every frontend redirect URI origin must be configured");
        }
    }

    Ok(())
}

fn invalid_login<T>(message: &str) -> Result<T, SecuritySchemeError> {
    Err(SecuritySchemeError::InvalidLoginConfiguration(
        message.to_string(),
    ))
}

fn has_duplicates(values: &[String]) -> bool {
    let mut unique = std::collections::HashSet::new();
    values.iter().any(|value| !unique.insert(value))
}

fn is_https_or_loopback_http(url: &url::Url) -> bool {
    if url.scheme() == "https" {
        return true;
    }
    if url.scheme() != "http" {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(host)) => is_localhost_domain(host),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// `localhost` and its subdomains are reserved for loopback (RFC 6761), and browsers treat them
/// as potentially trustworthy origins. Default local deployments use `<app>.localhost` domains.
fn is_localhost_domain(host: &str) -> bool {
    host == "localhost"
        || host
            .strip_suffix(".localhost")
            .is_some_and(|labels| labels.split('.').all(|label| !label.is_empty()))
}

#[cfg(test)]
mod callback_url_tests {
    use super::*;
    use test_r::test;

    #[test]
    fn callback_url_rejects_oauth_response_parameter_collisions() {
        for parameter in ["code", "error", "error_description", "state"] {
            assert!(
                validate_callback_url(&format!(
                    "https://api.example.com/oidc/callback?{parameter}=fixed"
                ))
                .is_err(),
                "callback URL containing {parameter} was accepted"
            );
        }
    }

    #[test]
    fn callback_url_accepts_https_and_loopback_http() {
        for url in [
            "https://api.example.com/auth/callback",
            "http://localhost:9006/auth/callback",
            "http://example.localhost:9006/auth/callback",
            "http://EXAMPLE.LOCALHOST:9006/auth/callback",
            "http://a.b.localhost/auth/callback",
            "http://127.0.0.1:9006/auth/callback",
            "http://[::1]:9006/auth/callback",
        ] {
            assert!(
                validate_callback_url(url).is_ok(),
                "callback URL {url} was rejected"
            );
        }
    }

    #[test]
    fn callback_url_rejects_non_loopback_http() {
        for url in [
            "http://example.com/auth/callback",
            "http://localhost.attacker.example/auth/callback",
            "http://evillocalhost/auth/callback",
            "http://localhost.evil/auth/callback",
            "http://.localhost/auth/callback",
            "http://a..localhost/auth/callback",
            "http://localhost./auth/callback",
            "http://example.localhost./auth/callback",
            "http://10.0.0.1/auth/callback",
            "ftp://example.localhost/auth/callback",
        ] {
            assert!(
                validate_callback_url(url).is_err(),
                "callback URL {url} was accepted"
            );
        }
    }

    #[test]
    fn pkce_login_accepts_localhost_subdomain_http_frontend() {
        let login = SecuritySchemeLogin::AuthorizationCodePkce(AuthorizationCodePkceConfig {
            redirect_uris: vec!["http://example.localhost:9006/app/callback".to_string()],
            origins: vec!["http://example.localhost:9006".to_string()],
        });
        assert!(validate_login(&login).is_ok());
    }

    #[test]
    fn pkce_login_rejects_localhost_lookalike_http_frontend() {
        let login = SecuritySchemeLogin::AuthorizationCodePkce(AuthorizationCodePkceConfig {
            redirect_uris: vec!["http://localhost.attacker.example/app/callback".to_string()],
            origins: vec!["http://localhost.attacker.example".to_string()],
        });
        assert!(validate_login(&login).is_err());
    }
}

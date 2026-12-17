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

use super::account_usage::AccountUsageService;
use super::account_usage::error::{AccountUsageError, LimitExceededError};
use super::application::ApplicationService;
use super::registry_change_notifier::{RegistryChangeNotifier, RequiresNotificationSignalExt};
use crate::repo::environment::{
    EnvironmentDefaultCardRef, EnvironmentRepo, EnvironmentRevisionRecord,
    EnvironmentVisibilityFilter, EnvironmentVisibilityScope,
};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::model::card::CardRecord;
use crate::repo::model::environment::EnvironmentRepoError;
use crate::repo::model::environment_plugin_grant::EnvironmentPluginGrantRecord;
use crate::repo::plugin::PluginRepo;
use crate::services::application::{ApplicationError, application_view_check};
use crate::services::decision::{
    Decisions, account_target, application_target, environment_target, environment_target_of,
    hide_refusal, refused_check,
};
use crate::services::deployment::environment_check;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{Application, ApplicationId, ApplicationName};
use golem_common::model::authority::{CatalogOperation, Operation, Resource};
use golem_common::model::card::owner::{ComponentOwnerPattern, EnvironmentOwnerPattern};
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    CardId, CardManagedBy, CardManagedByEnvironmentDefault, ClassPermissionPattern,
    ClassPermissionTarget, ComponentResourcePattern, EffectiveSurface, EnvironmentResourcePattern,
    EnvironmentVerb, PermissionPattern, PermissionTarget,
};
use golem_common::model::environment::{
    Environment, EnvironmentCreation, EnvironmentId, EnvironmentName, EnvironmentRevision,
    EnvironmentUpdate, EnvironmentWithDetails,
};
use golem_common::model::plugin_registration::PluginRegistrationId;
use golem_common::{IntoAnyhow, SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::repo::RepoError;
use std::fmt::Debug;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum EnvironmentError {
    #[error("Environment with this name already exists")]
    EnvironmentWithNameAlreadyExists,
    #[error("versionCheck cannot be enabled while the environment has mutable tool grants")]
    MutableToolGrantsInVersionCheckedEnvironment,
    #[error("Environment not found for id {0}")]
    EnvironmentNotFound(EnvironmentId),
    #[error("Environment not found for name {0}")]
    EnvironmentByNameNotFound(EnvironmentName),
    #[error("Application {0} not found")]
    ParentApplicationNotFound(ApplicationId),
    #[error("Concurrent update attempt")]
    ConcurrentModification,
    #[error(transparent)]
    LimitExceeded(LimitExceededError),
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for EnvironmentError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::EnvironmentWithNameAlreadyExists => self.to_string(),
            Self::MutableToolGrantsInVersionCheckedEnvironment => self.to_string(),
            Self::EnvironmentNotFound(_) => self.to_string(),
            Self::EnvironmentByNameNotFound(_) => self.to_string(),
            Self::ParentApplicationNotFound(_) => self.to_string(),
            Self::ConcurrentModification => self.to_string(),
            Self::LimitExceeded(inner) => inner.to_safe_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    EnvironmentError,
    RepoError,
    ApplicationError,
    EnvironmentRepoError
);

impl From<AccountUsageError> for EnvironmentError {
    fn from(value: AccountUsageError) -> Self {
        match value {
            AccountUsageError::LimitExceeded(inner) => EnvironmentError::LimitExceeded(inner),
            other => Self::InternalError(other.into_anyhow()),
        }
    }
}

pub struct EnvironmentService {
    environment_repo: Arc<dyn EnvironmentRepo>,
    application_service: Arc<ApplicationService>,
    account_usage_service: Arc<AccountUsageService>,
    plugin_repo: Arc<dyn PluginRepo>,
    builtin_plugin_owner_account_id: AccountId,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    decisions: Decisions,
}

impl EnvironmentService {
    pub fn new(
        environment_repo: Arc<dyn EnvironmentRepo>,
        application_service: Arc<ApplicationService>,
        account_usage_service: Arc<AccountUsageService>,
        plugin_repo: Arc<dyn PluginRepo>,
        builtin_plugin_owner_account_id: AccountId,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        decisions: Decisions,
    ) -> Self {
        Self {
            environment_repo,
            application_service,
            account_usage_service,
            plugin_repo,
            builtin_plugin_owner_account_id,
            registry_change_notifier,
            decisions,
        }
    }

    pub async fn create(
        &self,
        application_id: ApplicationId,
        data: EnvironmentCreation,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let application = self.parent_application(application_id).await?;
        let application_view = application_view_check(&application);
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::CreateEnvironment,
                    Resource::None,
                    application_target(application.account_id, application.id),
                ),
                vec![
                    application_view.clone(),
                    environment_permission_target(
                        &application.account_email,
                        &application.name,
                        &data.name,
                        EnvironmentVerb::Create,
                    ),
                ],
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &application_view, || {
                    EnvironmentError::ParentApplicationNotFound(application_id)
                })
            })?;

        self.account_usage_service
            .ensure_environment_within_limits(application.account_id)
            .await?;

        let record = EnvironmentRevisionRecord::creation(data, auth.actor_account_id());

        let builtin_plugins = self
            .plugin_repo
            .list_by_account(self.builtin_plugin_owner_account_id.0)
            .await?;

        let plugin_grants: Vec<EnvironmentPluginGrantRecord> = builtin_plugins
            .into_iter()
            .map(|p| {
                EnvironmentPluginGrantRecord::creation(
                    EnvironmentId(record.environment_id),
                    PluginRegistrationId(p.plugin_id),
                    auth.actor_account_id(),
                )
            })
            .collect();

        let default_card = environment_default_card_record(
            EnvironmentId(record.environment_id),
            &application.account_email,
            &application.name,
            &EnvironmentName(record.name.clone()),
        );

        let result = self
            .environment_repo
            .create_with_plugin_grants(application_id.0, record, default_card, plugin_grants)
            .await
            .map_err(|err| match err {
                EnvironmentRepoError::EnvironmentViolatesUniqueness => {
                    EnvironmentError::EnvironmentWithNameAlreadyExists
                }
                other => other.into(),
            })?
            .try_into_model(
                application.name,
                application.account_id,
                application.account_email,
            )?;

        Ok(result)
    }

    pub async fn list_default_card_refs_by_account(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<EnvironmentDefaultCardRef>, EnvironmentError> {
        Ok(self
            .environment_repo
            .list_default_card_refs_by_account(account_id.0)
            .await?)
    }

    pub async fn default_card_ref_by_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Option<EnvironmentDefaultCardRef>, EnvironmentError> {
        Ok(self
            .environment_repo
            .get_default_card_ref_by_environment(environment_id.0)
            .await?)
    }

    pub async fn update(
        &self,
        environment_id: EnvironmentId,
        update: EnvironmentUpdate,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let mut environment = self.get_unchecked(environment_id).await?;
        self.decide_on_environment(
            auth,
            CatalogOperation::UpdateEnvironment,
            &environment,
            vec![environment_check(&environment, EnvironmentVerb::Update)],
        )
        .await?;

        if update.current_revision != environment.revision {
            return Err(EnvironmentError::ConcurrentModification);
        };

        environment.revision = environment.revision.next()?;
        if let Some(new_name) = update.name {
            environment.name = new_name
        };
        if let Some(compatibility_check) = update.compatibility_check {
            environment.compatibility_check = compatibility_check;
        }
        if let Some(tool_compatibility_mode) = update.tool_compatibility_mode {
            environment.tool_compatibility_mode = tool_compatibility_mode;
        }
        if let Some(version_check) = update.version_check {
            environment.version_check = version_check;
        }
        if let Some(security_overrides) = update.security_overrides {
            environment.security_overrides = security_overrides;
        }

        let application_name = environment.application_name.clone();
        let owner_account_id = environment.owner_account_id;
        let owner_account_email = environment.owner_account_email.clone();
        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);
        let record = EnvironmentRevisionRecord::from_model(environment, audit);

        let result = self
            .environment_repo
            .update(record)
            .await
            .map_err(|err| match err {
                EnvironmentRepoError::ConcurrentModification => {
                    EnvironmentError::ConcurrentModification
                }
                EnvironmentRepoError::EnvironmentViolatesUniqueness => {
                    EnvironmentError::EnvironmentWithNameAlreadyExists
                }
                EnvironmentRepoError::MutableToolGrantsInVersionCheckedEnvironment => {
                    EnvironmentError::MutableToolGrantsInVersionCheckedEnvironment
                }
                other => other.into(),
            })?
            .try_into_model(application_name, owner_account_id, owner_account_email)?;

        Ok(result)
    }

    pub async fn delete(
        &self,
        environment_id: EnvironmentId,
        current_revision: EnvironmentRevision,
        auth: &AuthCtx,
    ) -> Result<(), EnvironmentError> {
        let mut environment = self.get_unchecked(environment_id).await?;
        self.decide_on_environment(
            auth,
            CatalogOperation::DeleteEnvironment,
            &environment,
            vec![environment_check(&environment, EnvironmentVerb::Delete)],
        )
        .await?;

        if current_revision != environment.revision {
            return Err(EnvironmentError::ConcurrentModification);
        };

        environment.revision = current_revision.next()?;

        let audit = DeletableRevisionAuditFields::deletion(auth.actor_account_id().0);
        let record = EnvironmentRevisionRecord::from_model(environment, audit);

        self.environment_repo
            .delete(record)
            .await
            .map_err(|err| match err {
                EnvironmentRepoError::ConcurrentModification => {
                    EnvironmentError::ConcurrentModification
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier);

        Ok(())
    }

    /// The environment, behind today's view check, without a decision: a caller that may not see
    /// the environment finds no environment. A service reads the parent environment of its own
    /// operation with it; the environment's own read is [`Self::view`].
    pub async fn get(
        &self,
        environment_id: EnvironmentId,
        include_deleted: bool,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let environment: Environment = self
            .environment_repo
            .get_by_id(environment_id.0, include_deleted)
            .await?
            .ok_or(EnvironmentError::EnvironmentNotFound(environment_id))?
            .try_into()?;
        auth.authorize_permission(&environment_view_check(&environment))
            .map_err(|_| EnvironmentError::EnvironmentNotFound(environment_id))?;
        Ok(environment)
    }

    /// The environment's own read: one decision, whose refusal is "environment not found".
    pub async fn view(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let environment = self.get_unchecked(environment_id).await?;
        self.decide_on_environment(
            auth,
            CatalogOperation::ViewEnvironment,
            &environment,
            vec![],
        )
        .await?;
        Ok(environment)
    }

    /// Decides `operation` on `environment` in one decision: today's view check of the
    /// environment, whose refusal is "environment not found", then `checks`, whose refusals keep
    /// their errors.
    async fn decide_on_environment(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        environment: &Environment,
        checks: Vec<PermissionTarget>,
    ) -> Result<(), EnvironmentError> {
        self.decisions
            .decide_in_environment(auth, operation, Resource::None, environment, checks, || {
                EnvironmentError::EnvironmentNotFound(environment.id)
            })
            .await?;
        Ok(())
    }

    /// The application that owns a new or named environment, without an access check. The
    /// caller's own decision checks the application's view first, whose refusal is "parent
    /// application not found".
    async fn parent_application(
        &self,
        application_id: ApplicationId,
    ) -> Result<Application, EnvironmentError> {
        self.application_service
            .get_unchecked(application_id)
            .await
            .map_err(|err| parent_application_error(err, application_id))
    }

    /// Loads only the environment's ownership triple, **without** enforcing
    /// `EnvironmentVerb::View`.
    ///
    /// This is for building the permission target of a *narrower*, resource-scoped grant
    /// (by-path / by-name lookups), so that a caller holding only the resource permission is
    /// authorized against the resource directly — matching the behaviour of the ID-based
    /// lookups. The returned owner is always passed to a subsequent resource authorization
    /// check; never return the `Environment` itself (or any non-ownership data) from here.
    /// The environment, without an access check.
    pub async fn get_unchecked(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, EnvironmentError> {
        Ok(self
            .environment_repo
            .get_by_id(environment_id.0, false)
            .await?
            .ok_or(EnvironmentError::EnvironmentNotFound(environment_id))?
            .try_into()?)
    }

    pub async fn get_owner_unchecked(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<EnvironmentOwnerPattern, EnvironmentError> {
        let environment = self.get_unchecked(environment_id).await?;

        Ok(EnvironmentOwnerPattern::Environment {
            account: environment.owner_account_email,
            application: environment.application_name,
            environment: environment.name,
        })
    }

    pub async fn get_in_application(
        &self,
        application_id: ApplicationId,
        name: &EnvironmentName,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let application = self.parent_application(application_id).await?;
        let application_view = application_view_check(&application);
        let not_found = || EnvironmentError::EnvironmentByNameNotFound(name.clone());

        let Some(record) = self
            .environment_repo
            .get_by_name(application_id.0, &name.0)
            .await?
        else {
            // No environment has the name, so the application's view decides the answer, as the
            // application's own read: a caller that may not see the application does not learn
            // that the name is free.
            self.application_service
                .get(application_id, auth)
                .await
                .map_err(|err| parent_application_error(err, application_id))?;
            return Err(not_found());
        };
        let environment = record.try_into_model(
            application.name.clone(),
            application.account_id,
            application.account_email.clone(),
        )?;

        let view = environment_view_check(&environment);
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::ViewEnvironment,
                    Resource::None,
                    environment_target_of(&environment),
                ),
                vec![application_view.clone(), view.clone()],
            )
            .await
            .map_err(|error| {
                if refused_check(&error) == Some(&application_view) {
                    EnvironmentError::ParentApplicationNotFound(application_id)
                } else {
                    hide_refusal(error, &view, not_found)
                }
            })?;

        Ok(environment)
    }

    pub async fn list_in_application(
        &self,
        application_id: ApplicationId,
        auth: &AuthCtx,
    ) -> Result<Vec<Environment>, EnvironmentError> {
        let application = self.parent_application(application_id).await?;
        let application_view = application_view_check(&application);
        let listing = Operation::single(
            CatalogOperation::ListEnvironments,
            Resource::None,
            application_target(application.account_id, application.id),
        );
        self.decisions
            .decide(auth, listing.clone(), application_view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &application_view, || {
                    EnvironmentError::ParentApplicationNotFound(application_id)
                })
            })?;

        let environments = self
            .environment_repo
            .list_by_app(application_id.0)
            .await?
            .into_iter()
            .map(|record| {
                record.try_into_model(
                    application.name.clone(),
                    application.account_id,
                    application.account_email.clone(),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let rows = self.decisions.rows();
        let mut visible = Vec::with_capacity(environments.len());
        for environment in environments {
            let row = listing
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|listing| listing.row(environment_target_of(&environment)));
            if rows
                .decide_row(auth, row, environment_view_check(&environment))
                .await?
            {
                visible.push(environment);
            }
        }
        Ok(visible)
    }

    pub async fn list_visible_environments(
        &self,
        account_email: Option<&AccountEmail>,
        app_name: Option<&ApplicationName>,
        env_name: Option<&EnvironmentName>,
        auth: &AuthCtx,
    ) -> Result<Vec<EnvironmentWithDetails>, EnvironmentError> {
        // When we go for an admin ui / view, this should be extended with an optional, admin-only parameter that allows listing for a different account.
        let visibility_filter = visible_environment_filter(auth);

        // The listing has no check of its own today: each environment that it hands out is
        // decided as its own view.
        let listing = Operation::single(
            CatalogOperation::ListVisibleEnvironments,
            Resource::None,
            account_target(auth.access_account_id()),
        );
        self.decisions
            .decide_not_checked_today(auth, listing.clone())
            .await?;

        let candidates = self
            .environment_repo
            .list_visible_to_account(
                auth.access_account_id().0,
                &visibility_filter,
                account_email.map(|ae| ae.as_str()),
                app_name.map(|an| an.0.as_str()),
                env_name.map(|en| en.0.as_str()),
            )
            .await?
            .into_iter()
            .map(EnvironmentWithDetails::try_from)
            .collect::<Result<Vec<_>, _>>()?;

        // The repo fetches candidates; card authorization decides visibility.
        let rows = self.decisions.rows();
        let mut visible = Vec::with_capacity(candidates.len());
        for environment in candidates {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row(environment_target(
                    environment.account.id,
                    environment.application.id,
                    environment.environment.id,
                ))
            });
            let view = environment_permission_target(
                &environment.account.email,
                &environment.application.name,
                &environment.environment.name,
                EnvironmentVerb::View,
            );
            if rows.decide_row(auth, row, view).await? {
                visible.push(environment);
            }
        }
        Ok(visible)
    }
}

/// The parent application's error as the environment's: an application that is missing or
/// that the caller may not see is "parent application not found".
fn parent_application_error(
    error: ApplicationError,
    application_id: ApplicationId,
) -> EnvironmentError {
    match error {
        ApplicationError::ApplicationNotFound(_) => {
            EnvironmentError::ParentApplicationNotFound(application_id)
        }
        ApplicationError::Unauthorized(error) => error.into(),
        other => other.into(),
    }
}

fn visible_environment_filter(auth: &AuthCtx) -> EnvironmentVisibilityFilter {
    match auth {
        AuthCtx::System => EnvironmentVisibilityFilter::All,
        AuthCtx::User(user) => visible_environment_filter_from_surface(&user.effective_surface),
        AuthCtx::AdminImpersonation(ctx) => {
            visible_environment_filter_from_surface(&ctx.effective_surface)
        }
        AuthCtx::Agent(agent) => {
            EnvironmentVisibilityFilter::from_scopes([EnvironmentVisibilityScope::account(
                agent.account_email.as_str(),
            )])
        }
    }
}

fn environment_default_card_record(
    environment_id: EnvironmentId,
    account_email: &AccountEmail,
    application_name: &ApplicationName,
    environment_name: &EnvironmentName,
) -> CardRecord {
    let environment_owner = EnvironmentOwnerPattern::Environment {
        account: account_email.clone(),
        application: application_name.clone(),
        environment: environment_name.clone(),
    };
    let component_owner = ComponentOwnerPattern::EnvironmentComponents {
        account: account_email.clone(),
        application: application_name.clone(),
        environment: environment_name.clone(),
    };
    let recipient = RecipientPattern::Account {
        account: account_email.clone(),
    };

    CardRecord::creation(
        CardId::new(),
        Vec::new(),
        vec![
            PermissionPattern::Environment(ClassPermissionPattern {
                verb: None,
                owner: environment_owner,
                recipient: recipient.clone(),
                resource: EnvironmentResourcePattern::Any,
            }),
            PermissionPattern::Component(ClassPermissionPattern {
                verb: None,
                owner: component_owner,
                recipient,
                resource: ComponentResourcePattern::Any,
            }),
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        Some(CardManagedBy::EnvironmentDefault(
            CardManagedByEnvironmentDefault { environment_id },
        )),
    )
}

fn visible_environment_filter_from_surface(
    effective_surface: &EffectiveSurface,
) -> EnvironmentVisibilityFilter {
    EnvironmentVisibilityFilter::from_scopes(
        effective_surface
            .lower
            .iter()
            .flat_map(|surface| surface.positive.iter())
            .filter_map(visible_environment_scope_from_target),
    )
}

fn visible_environment_scope_from_target(
    target: &PermissionTarget,
) -> Option<EnvironmentVisibilityScope> {
    let PermissionTarget::Environment(target) = target else {
        return None;
    };

    if !matches!(target.verb, None | Some(EnvironmentVerb::View)) {
        return None;
    }

    match &target.owner {
        EnvironmentOwnerPattern::AnyEnvironments => {
            Some(EnvironmentVisibilityScope::any_owner(None))
        }
        EnvironmentOwnerPattern::AccountEnvironments { account } => {
            Some(EnvironmentVisibilityScope {
                account_email: Some(account.as_str().to_string()),
                app_name: None,
                env_name: None,
            })
        }
        EnvironmentOwnerPattern::ApplicationEnvironments {
            account,
            application,
        } => Some(EnvironmentVisibilityScope::application(
            account.as_str(),
            application.0.clone(),
            None,
        )),
        EnvironmentOwnerPattern::Environment {
            account,
            application,
            environment,
        } => Some(EnvironmentVisibilityScope::application(
            account.as_str(),
            application.0.clone(),
            Some(environment.0.clone()),
        )),
    }
}

pub(crate) fn environment_permission_target(
    account_email: &AccountEmail,
    application_name: &ApplicationName,
    environment_name: &EnvironmentName,
    verb: EnvironmentVerb,
) -> PermissionTarget {
    PermissionTarget::Environment(ClassPermissionTarget {
        verb: Some(verb),
        owner: EnvironmentOwnerPattern::Environment {
            account: account_email.clone(),
            application: application_name.clone(),
            environment: environment_name.clone(),
        },
        resource: EnvironmentResourcePattern::Any,
    })
}

/// Today's view check of `environment`.
pub(crate) fn environment_view_check(environment: &Environment) -> PermissionTarget {
    environment_check(environment, EnvironmentVerb::View)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::card::{EffectiveSurface, GrantSurface};
    use test_r::test;

    fn environment_target(
        account: &str,
        application: &str,
        environment: &str,
        verb: Option<EnvironmentVerb>,
        resource: EnvironmentResourcePattern,
    ) -> PermissionTarget {
        PermissionTarget::Environment(ClassPermissionTarget {
            verb,
            owner: EnvironmentOwnerPattern::Environment {
                account: AccountEmail::new(account),
                application: ApplicationName(application.to_string()),
                environment: EnvironmentName(environment.to_string()),
            },
            resource,
        })
    }

    #[test]
    fn visible_environment_filter_uses_lower_view_grants_only_and_normalizes_scopes() {
        let surface = EffectiveSurface {
            source_card_ids: Vec::new(),
            lower: vec![GrantSurface {
                positive: vec![
                    PermissionTarget::Environment(ClassPermissionTarget {
                        verb: Some(EnvironmentVerb::View),
                        owner: EnvironmentOwnerPattern::AccountEnvironments {
                            account: AccountEmail::new("owner@golem"),
                        },
                        resource: EnvironmentResourcePattern::Any,
                    }),
                    environment_target(
                        "owner@golem",
                        "narrower-app",
                        "narrower-env",
                        Some(EnvironmentVerb::View),
                        EnvironmentResourcePattern::Any,
                    ),
                    environment_target(
                        "shared@golem",
                        "shared-app",
                        "shared-env",
                        Some(EnvironmentVerb::View),
                        EnvironmentResourcePattern::Any,
                    ),
                    environment_target(
                        "ignored@golem",
                        "ignored-app",
                        "ignored-env",
                        Some(EnvironmentVerb::Deploy),
                        EnvironmentResourcePattern::Any,
                    ),
                ],
                negative: vec![environment_target(
                    "owner@golem",
                    "negative-app",
                    "negative-env",
                    Some(EnvironmentVerb::View),
                    EnvironmentResourcePattern::Any,
                )],
            }],
            upper: Vec::new(),
        };

        let filter = visible_environment_filter_from_surface(&surface);

        assert_eq!(
            filter,
            EnvironmentVisibilityFilter::Scopes(vec![
                EnvironmentVisibilityScope {
                    account_email: Some("owner@golem".to_string()),
                    app_name: None,
                    env_name: None,
                },
                EnvironmentVisibilityScope {
                    account_email: Some("shared@golem".to_string()),
                    app_name: Some("shared-app".to_string()),
                    env_name: Some("shared-env".to_string()),
                },
            ])
        );
    }
}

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
use crate::services::application::ApplicationError;
use crate::services::decision::{Decisions, application_target};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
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
use golem_service_base::repo::{RepoError, SqlDateTime};
use std::fmt::Debug;
use std::sync::Arc;
use tap::Pipe;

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
    #[error("Environment {0} is not deleted")]
    EnvironmentNotDeleted(EnvironmentId),
    #[error("The restore deadline of environment {0} has passed")]
    RestoreDeadlinePassed(EnvironmentId),
    #[error("The application of environment {0} is deleted")]
    ApplicationOfEnvironmentDeleted(EnvironmentId),
    #[error("The account of environment {0} is deleted")]
    AccountOfEnvironmentDeleted(EnvironmentId),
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
            Self::EnvironmentNotDeleted(_) => self.to_string(),
            Self::RestoreDeadlinePassed(_) => self.to_string(),
            Self::ApplicationOfEnvironmentDeleted(_) => self.to_string(),
            Self::AccountOfEnvironmentDeleted(_) => self.to_string(),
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
    deletion_grace_period: std::time::Duration,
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
        deletion_grace_period: std::time::Duration,
    ) -> Self {
        Self {
            environment_repo,
            application_service,
            account_usage_service,
            plugin_repo,
            builtin_plugin_owner_account_id,
            registry_change_notifier,
            decisions,
            deletion_grace_period,
        }
    }

    pub async fn create(
        &self,
        application_id: ApplicationId,
        data: EnvironmentCreation,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let application = self
            .application_service
            .get(application_id, auth)
            .await
            .map_err(|err| match err {
                ApplicationError::ApplicationNotFound(application_id) => {
                    EnvironmentError::ParentApplicationNotFound(application_id)
                }
                other => other.into(),
            })?;

        self.decisions
            .decide(
                auth,
                Operation::single(
                    CatalogOperation::CreateEnvironment,
                    Resource::None,
                    application_target(application.account_id, application.id),
                ),
                environment_permission_target(
                    &application.account_email,
                    &application.name,
                    &data.name,
                    EnvironmentVerb::Create,
                ),
            )
            .await?;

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

    /// Returns whether the registry has the environment, also when the environment, its
    /// application or its account is deleted.
    pub async fn exists_including_deleted(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<bool, EnvironmentError> {
        Ok(self
            .environment_repo
            .get_restore_target(environment_id.0)
            .await?
            .is_some())
    }

    pub async fn update(
        &self,
        environment_id: EnvironmentId,
        update: EnvironmentUpdate,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let mut environment = self.get(environment_id, false, auth).await?;

        authorize_environment_model(auth, &environment, EnvironmentVerb::Update)?;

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
        let mut environment = self.get(environment_id, false, auth).await?;

        authorize_environment_model(auth, &environment, EnvironmentVerb::Delete)?;

        if current_revision != environment.revision {
            return Err(EnvironmentError::ConcurrentModification);
        };

        environment.revision = current_revision.next()?;

        let audit = DeletableRevisionAuditFields::deletion(auth.actor_account_id().0);
        let restore_deadline = audit
            .created_at
            .as_utc()
            .checked_add(self.deletion_grace_period)
            .map_err(|error| anyhow::anyhow!("Invalid restore deadline: {error}"))?;
        let record = EnvironmentRevisionRecord::from_model(environment, audit);

        self.environment_repo
            .delete(record, restore_deadline.into())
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

    /// Restores a deleted environment. It needs the permission that delete needs. A caller
    /// that cannot view the environment gets `EnvironmentNotFound` before each other refusal.
    pub async fn restore(
        &self,
        environment_id: EnvironmentId,
        current_revision: EnvironmentRevision,
        auth: &AuthCtx,
    ) -> Result<Environment, EnvironmentError> {
        let target = self
            .environment_repo
            .get_restore_target(environment_id.0)
            .await?
            .ok_or(EnvironmentError::EnvironmentNotFound(environment_id))?;
        let application_deleted = target.application_deleted;
        let account_deleted = target.account_deleted;
        let restore_deadline = target.environment.restore_deadline.clone();
        let environment_deleted = target.environment_deleted_at.is_some();
        let mut environment: Environment = target.environment.try_into()?;

        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);
        restore_refusal(
            auth,
            &environment,
            environment_deleted,
            account_deleted,
            application_deleted,
            restore_deadline.as_ref(),
            current_revision,
            &audit.created_at,
        )?;

        environment.revision = current_revision.next()?;
        let application_name = environment.application_name.clone();
        let owner_account_id = environment.owner_account_id;
        let owner_account_email = environment.owner_account_email.clone();
        let record = EnvironmentRevisionRecord::from_model(environment, audit);

        self.environment_repo
            .restore(record)
            .await
            .map_err(|err| match err {
                EnvironmentRepoError::EnvironmentViolatesUniqueness => {
                    EnvironmentError::EnvironmentWithNameAlreadyExists
                }
                EnvironmentRepoError::ConcurrentModification => {
                    EnvironmentError::ConcurrentModification
                }
                other => other.into(),
            })?
            .try_into_model(application_name, owner_account_id, owner_account_email)
            .map_err(Into::into)
    }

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

        authorize_environment_model(auth, &environment, EnvironmentVerb::View)
            .map_err(|_| EnvironmentError::EnvironmentNotFound(environment_id))?;

        Ok(environment)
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
        let application = self
            .application_service
            .get(application_id, auth)
            .await
            .map_err(|err| match err {
                ApplicationError::ApplicationNotFound(application_id) => {
                    EnvironmentError::ParentApplicationNotFound(application_id)
                }
                other => other.into(),
            })?;

        authorize_environment_permission(
            auth,
            &application.account_email,
            &application.name,
            name,
            EnvironmentVerb::View,
        )
        .map_err(|_| EnvironmentError::EnvironmentByNameNotFound(name.clone()))?;

        let result = self
            .environment_repo
            .get_by_name(application_id.0, &name.0)
            .await?
            .ok_or(EnvironmentError::EnvironmentByNameNotFound(name.clone()))?
            .try_into_model(
                application.name,
                application.account_id,
                application.account_email,
            )?;

        Ok(result)
    }

    pub async fn list_in_application(
        &self,
        application_id: ApplicationId,
        auth: &AuthCtx,
    ) -> Result<Vec<Environment>, EnvironmentError> {
        let application = self
            .application_service
            .get(application_id, auth)
            .await
            .map_err(|err| match err {
                ApplicationError::ApplicationNotFound(application_id) => {
                    EnvironmentError::ParentApplicationNotFound(application_id)
                }
                other => other.into(),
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

        Ok(environments
            .into_iter()
            .filter(|environment| {
                authorize_environment_model(auth, environment, EnvironmentVerb::View).is_ok()
            })
            .collect())
    }

    pub async fn list_visible_environments(
        &self,
        account_email: Option<&AccountEmail>,
        app_name: Option<&ApplicationName>,
        env_name: Option<&EnvironmentName>,
        include_deleted: bool,
        auth: &AuthCtx,
    ) -> Result<Vec<EnvironmentWithDetails>, EnvironmentError> {
        // When we go for an admin ui / view, this should be extended with an optional, admin-only parameter that allows listing for a different account.
        let visibility_filter = visible_environment_filter(auth);

        self.environment_repo
            .list_visible_to_account(
                auth.access_account_id().0,
                &visibility_filter,
                account_email.map(|ae| ae.as_str()),
                app_name.map(|an| an.0.as_str()),
                env_name.map(|en| en.0.as_str()),
                include_deleted,
            )
            .await?
            .into_iter()
            .map(EnvironmentWithDetails::try_from)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            // The repo fetches candidates; card authorization decides visibility.
            .filter(|e| authorize_environment_details(auth, e, EnvironmentVerb::View).is_ok())
            .collect::<Vec<_>>()
            .pipe(Ok)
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

fn authorize_environment_permission(
    auth: &AuthCtx,
    account_email: &AccountEmail,
    application_name: &ApplicationName,
    environment_name: &EnvironmentName,
    verb: EnvironmentVerb,
) -> Result<(), AuthorizationError> {
    auth.authorize_permission(&environment_permission_target(
        account_email,
        application_name,
        environment_name,
        verb,
    ))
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

/// Decides whether a restore of `environment` at `now` is refused, and with which error. The
/// checks run in this order: the view permission, the delete permission, the deleted state, the
/// revision, the deleted account, the deleted application and the deadline.
fn restore_refusal(
    auth: &AuthCtx,
    environment: &Environment,
    environment_deleted: bool,
    account_deleted: bool,
    application_deleted: bool,
    restore_deadline: Option<&SqlDateTime>,
    current_revision: EnvironmentRevision,
    now: &SqlDateTime,
) -> Result<(), EnvironmentError> {
    let environment_id = environment.id;
    authorize_environment_model(auth, environment, EnvironmentVerb::View)
        .map_err(|_| EnvironmentError::EnvironmentNotFound(environment_id))?;
    authorize_environment_model(auth, environment, EnvironmentVerb::Delete)?;

    if !environment_deleted {
        return Err(EnvironmentError::EnvironmentNotDeleted(environment_id));
    }
    if current_revision != environment.revision {
        return Err(EnvironmentError::ConcurrentModification);
    }
    if account_deleted {
        return Err(EnvironmentError::AccountOfEnvironmentDeleted(
            environment_id,
        ));
    }
    if application_deleted {
        return Err(EnvironmentError::ApplicationOfEnvironmentDeleted(
            environment_id,
        ));
    }
    if restore_deadline.is_none_or(|deadline| *now.as_utc() >= *deadline.as_utc()) {
        return Err(EnvironmentError::RestoreDeadlinePassed(environment_id));
    }
    Ok(())
}

fn authorize_environment_model(
    auth: &AuthCtx,
    environment: &Environment,
    verb: EnvironmentVerb,
) -> Result<(), AuthorizationError> {
    authorize_environment_permission(
        auth,
        &environment.owner_account_email,
        &environment.application_name,
        &environment.name,
        verb,
    )
}

fn authorize_environment_details(
    auth: &AuthCtx,
    environment: &EnvironmentWithDetails,
    verb: EnvironmentVerb,
) -> Result<(), AuthorizationError> {
    authorize_environment_permission(
        auth,
        &environment.account.email,
        &environment.application.name,
        &environment.environment.name,
        verb,
    )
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

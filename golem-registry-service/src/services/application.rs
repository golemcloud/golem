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

use super::account::{AccountError, AccountService};
use super::account_usage::AccountUsageService;
use super::account_usage::error::{AccountUsageError, LimitExceededError};
use super::registry_change_notifier::{RegistryChangeNotifier, RequiresNotificationSignalExt};
use crate::repo::application::ApplicationRepo;
use crate::repo::model::application::{ApplicationRepoError, ApplicationRevisionRecord};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::services::account::account_permission_target;
use crate::services::decision::{
    Decisions, account_target, application_target, hide_refusal, refused_check,
};
use golem_common::model::account::{Account, AccountEmail, AccountId};
use golem_common::model::application::{
    Application, ApplicationCreation, ApplicationId, ApplicationName, ApplicationRevision,
    ApplicationUpdate,
};
use golem_common::model::authority::{CatalogOperation, Operation, Resource};
use golem_common::model::card::owner::ApplicationOwnerPattern;
use golem_common::model::card::{
    AccountVerb, ApplicationResourcePattern, ApplicationVerb, ClassPermissionTarget,
    PermissionTarget,
};
use golem_common::{IntoAnyhow, SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use std::fmt::Debug;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum ApplicationError {
    #[error("Application with this name already exists")]
    ApplicationWithNameAlreadyExists,
    #[error("Application not found for id {0}")]
    ApplicationNotFound(ApplicationId),
    #[error("Application not found for name {0}")]
    ApplicationByNameNotFound(ApplicationName),
    #[error("Parent account not found {0}")]
    ParentAccountNotFound(AccountId),
    #[error("Concurrent update attempt")]
    ConcurrentModification,
    #[error(transparent)]
    LimitExceeded(LimitExceededError),
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for ApplicationError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::ApplicationWithNameAlreadyExists => self.to_string(),
            Self::ApplicationNotFound(_) => self.to_string(),
            Self::ApplicationByNameNotFound(_) => self.to_string(),
            Self::ParentAccountNotFound(_) => self.to_string(),
            Self::ConcurrentModification => self.to_string(),
            Self::LimitExceeded(inner) => inner.to_safe_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(ApplicationError, ApplicationRepoError, AccountError);

impl From<AccountUsageError> for ApplicationError {
    fn from(value: AccountUsageError) -> Self {
        match value {
            AccountUsageError::LimitExceeded(inner) => ApplicationError::LimitExceeded(inner),
            other => Self::InternalError(other.into_anyhow()),
        }
    }
}

pub struct ApplicationService {
    application_repo: Arc<dyn ApplicationRepo>,
    account_service: Arc<AccountService>,
    account_usage_service: Arc<AccountUsageService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    decisions: Decisions,
}

impl ApplicationService {
    pub fn new(
        application_repo: Arc<dyn ApplicationRepo>,
        account_service: Arc<AccountService>,
        account_usage_service: Arc<AccountUsageService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        decisions: Decisions,
    ) -> Self {
        Self {
            application_repo,
            account_service,
            account_usage_service,
            registry_change_notifier,
            decisions,
        }
    }

    pub async fn create(
        &self,
        account_id: AccountId,
        data: ApplicationCreation,
        auth: &AuthCtx,
    ) -> Result<Application, ApplicationError> {
        let account = self.parent_account(account_id).await?;
        let account_view = account_permission_target(&account.email, AccountVerb::View);
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::CreateApplication,
                    Resource::None,
                    account_target(account.id),
                ),
                vec![
                    account_view.clone(),
                    application_permission_target(
                        &account.email,
                        &data.name,
                        ApplicationVerb::Create,
                    ),
                ],
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &account_view, || {
                    ApplicationError::ParentAccountNotFound(account_id)
                })
            })?;

        self.account_usage_service
            .ensure_application_within_limits(account_id)
            .await?;

        let application = Application {
            id: ApplicationId::new(),
            revision: ApplicationRevision::INITIAL,
            account_id,
            account_email: account.email.clone(),
            name: data.name,
        };

        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);
        let record = ApplicationRevisionRecord::from_model(application, audit);

        let result = self
            .application_repo
            .create(account_id.0, record)
            .await
            .map_err(|err| match err {
                ApplicationRepoError::ApplicationViolatesUniqueness => {
                    ApplicationError::ApplicationWithNameAlreadyExists
                }
                other => other.into(),
            })?
            .try_into_model(account.email)?;

        Ok(result)
    }

    pub async fn update(
        &self,
        application_id: ApplicationId,
        update: ApplicationUpdate,
        auth: &AuthCtx,
    ) -> Result<Application, ApplicationError> {
        let mut application = self.get_unchecked(application_id).await?;
        self.decide_on_application(
            auth,
            CatalogOperation::UpdateApplication,
            &application,
            Some(ApplicationVerb::Update),
        )
        .await?;

        if update.current_revision != application.revision {
            return Err(ApplicationError::ConcurrentModification);
        };

        application.revision = application.revision.next()?;
        if let Some(new_name) = update.name {
            application.name = new_name
        };

        let account_email = application.account_email.clone();
        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);
        let record = ApplicationRevisionRecord::from_model(application, audit);

        let result = self
            .application_repo
            .update(record)
            .await
            .map_err(|err| match err {
                ApplicationRepoError::ConcurrentModification => {
                    ApplicationError::ConcurrentModification
                }
                ApplicationRepoError::ApplicationViolatesUniqueness => {
                    ApplicationError::ApplicationWithNameAlreadyExists
                }
                other => other.into(),
            })?
            .try_into_model(account_email)?;

        Ok(result)
    }

    pub async fn delete(
        &self,
        application_id: ApplicationId,
        current_revision: ApplicationRevision,
        auth: &AuthCtx,
    ) -> Result<(), ApplicationError> {
        let mut application = self.get_unchecked(application_id).await?;
        self.decide_on_application(
            auth,
            CatalogOperation::DeleteApplication,
            &application,
            Some(ApplicationVerb::Delete),
        )
        .await?;

        if current_revision != application.revision {
            return Err(ApplicationError::ConcurrentModification);
        };

        application.revision = application.revision.next()?;

        let audit = DeletableRevisionAuditFields::deletion(auth.actor_account_id().0);
        let record = ApplicationRevisionRecord::from_model(application, audit);

        self.application_repo
            .delete(record)
            .await
            .map_err(|err| match err {
                ApplicationRepoError::ConcurrentModification => {
                    ApplicationError::ConcurrentModification
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier);

        Ok(())
    }

    /// The application, behind today's view check, without a decision: a caller that may not see
    /// the application finds no application. A service reads the parent application of its own
    /// operation with it; the application's own read is [`Self::view`].
    pub async fn get(
        &self,
        application_id: ApplicationId,
        auth: &AuthCtx,
    ) -> Result<Application, ApplicationError> {
        let application = self.get_unchecked(application_id).await?;
        auth.authorize_permission(&application_view_check(&application))
            .map_err(|_| ApplicationError::ApplicationNotFound(application_id))?;
        Ok(application)
    }

    /// The application's own read: one decision, whose refusal is "application not found".
    pub async fn view(
        &self,
        application_id: ApplicationId,
        auth: &AuthCtx,
    ) -> Result<Application, ApplicationError> {
        let application = self.get_unchecked(application_id).await?;
        self.decide_on_application(auth, CatalogOperation::ViewApplication, &application, None)
            .await?;
        Ok(application)
    }

    /// The application, without an access check. The caller's own decision checks the
    /// application's view, as [`Self::view`] does.
    pub(crate) async fn get_unchecked(
        &self,
        application_id: ApplicationId,
    ) -> Result<Application, ApplicationError> {
        Ok(self
            .application_repo
            .get_by_id(application_id.0)
            .await?
            .ok_or(ApplicationError::ApplicationNotFound(application_id))?
            .try_into()?)
    }

    /// Decides `operation` on `application` in one decision: today's view check of the
    /// application, whose refusal is "application not found", then today's check of `verb`.
    async fn decide_on_application(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        application: &Application,
        verb: Option<ApplicationVerb>,
    ) -> Result<(), ApplicationError> {
        let view = application_view_check(application);
        let checks = std::iter::once(view.clone())
            .chain(verb.map(|verb| {
                application_permission_target(&application.account_email, &application.name, verb)
            }))
            .collect();
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    operation,
                    Resource::None,
                    application_target(application.account_id, application.id),
                ),
                checks,
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    ApplicationError::ApplicationNotFound(application.id)
                })
            })?;
        Ok(())
    }

    /// The account that owns a new or named application, without an access check. The caller's
    /// own decision checks the account's view first, whose refusal is "parent account not
    /// found".
    async fn parent_account(&self, account_id: AccountId) -> Result<Account, ApplicationError> {
        self.account_service
            .get_unchecked(account_id)
            .await
            .map_err(|err| match err {
                AccountError::AccountNotFound(_) => {
                    ApplicationError::ParentAccountNotFound(account_id)
                }
                other => other.into(),
            })
    }

    pub async fn get_in_account(
        &self,
        account_id: AccountId,
        name: &ApplicationName,
        auth: &AuthCtx,
    ) -> Result<Application, ApplicationError> {
        let account = self.parent_account(account_id).await?;
        let account_view = account_permission_target(&account.email, AccountVerb::View);
        let not_found = || ApplicationError::ApplicationByNameNotFound(name.clone());

        let Some(record) = self
            .application_repo
            .get_by_name(account_id.0, &name.0)
            .await?
        else {
            // No application has the name, so the account's view decides the answer, as the
            // account's own read: a caller that may not see the account does not learn that the
            // name is free.
            self.account_service
                .get(account_id, auth)
                .await
                .map_err(|err| match err {
                    AccountError::AccountNotFound(_) | AccountError::Unauthorized(_) => {
                        ApplicationError::ParentAccountNotFound(account_id)
                    }
                    other => other.into(),
                })?;
            return Err(not_found());
        };
        let application: Application = record.try_into_model(account.email.clone())?;

        let view = application_view_check(&application);
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::ViewApplication,
                    Resource::None,
                    application_target(application.account_id, application.id),
                ),
                vec![account_view.clone(), view.clone()],
            )
            .await
            .map_err(|error| {
                if refused_check(&error) == Some(&account_view) {
                    ApplicationError::ParentAccountNotFound(account_id)
                } else {
                    hide_refusal(error, &view, not_found)
                }
            })?;

        Ok(application)
    }

    pub async fn list_in_account(
        &self,
        account_id: AccountId,
        auth: &AuthCtx,
    ) -> Result<Vec<Application>, ApplicationError> {
        let account = self.parent_account(account_id).await?;
        let account_view = account_permission_target(&account.email, AccountVerb::View);
        let listing = Operation::single(
            CatalogOperation::ListApplications,
            Resource::None,
            account_target(account_id),
        );
        self.decisions
            .decide(auth, listing.clone(), account_view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &account_view, || {
                    ApplicationError::ParentAccountNotFound(account_id)
                })
            })?;

        let result = self
            .application_repo
            .list_by_owner(account_id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into_model(account.email.clone()))
            .collect::<Result<Vec<_>, _>>()?;

        // Each application that the listing hands out gets its own view decision. An application
        // that the caller may not view is left out without a record or a metric.
        let rows = self.decisions.rows();
        let mut visible = Vec::with_capacity(result.len());
        for application in result {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row(application_target(application.account_id, application.id))
            });
            if rows
                .decide_row(auth, row, application_view_check(&application))
                .await?
            {
                visible.push(application);
            }
        }
        Ok(visible)
    }
}

/// Today's view check of `application`.
pub(crate) fn application_view_check(application: &Application) -> PermissionTarget {
    application_permission_target(
        &application.account_email,
        &application.name,
        ApplicationVerb::View,
    )
}

pub(crate) fn application_permission_target(
    account_email: &AccountEmail,
    application_name: &ApplicationName,
    verb: ApplicationVerb,
) -> PermissionTarget {
    PermissionTarget::Application(ClassPermissionTarget {
        verb: Some(verb),
        owner: ApplicationOwnerPattern::Application {
            account: account_email.clone(),
            application: application_name.clone(),
        },
        resource: ApplicationResourcePattern,
    })
}

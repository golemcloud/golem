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

use super::domain_registration::environment_owner;
use super::environment::{EnvironmentError, EnvironmentService, environment_view_check};
use super::registry_change_notifier::{RegistryChangeNotifier, RequiresNotificationSignalExt};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::model::retry_policy::{
    RetryPolicyAuthExtRevisionRecord, RetryPolicyCreationRecord, RetryPolicyRepoError,
    RetryPolicyRevisionRecord,
};
use crate::repo::retry_policy::RetryPolicyRepo;
use crate::services::decision::{
    Decisions, environment_target, environment_target_of, hide_refusal,
};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{CatalogOperation, Operation, OperationShapeError, Resource};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentRetryPolicyName, EnvironmentRetryPolicyResourcePattern,
    EnvironmentRetryPolicyVerb, PermissionTarget,
};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::retry_policy::{
    RetryPolicyCreation, RetryPolicyId, RetryPolicyRevision, RetryPolicyUpdate,
};
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::model::retry_policy::StoredRetryPolicy;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum RetryPolicyError {
    #[error("Invalid predicate JSON: {0}")]
    InvalidPredicateJson(String),
    #[error("Invalid policy JSON: {0}")]
    InvalidPolicyJson(String),
    #[error("Retry policy for name {name} already exists in environment")]
    RetryPolicyForNameAlreadyExists { name: String },
    #[error("Environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Retry policy {0} not found")]
    RetryPolicyNotFound(RetryPolicyId),
    #[error("Retry policy {name} not found in environment {environment_id}")]
    RetryPolicyByNameNotFound {
        environment_id: EnvironmentId,
        name: String,
    },
    #[error("Concurrent update attempt")]
    ConcurrentModification,
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for RetryPolicyError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::InvalidPredicateJson(_) => self.to_string(),
            Self::InvalidPolicyJson(_) => self.to_string(),
            Self::RetryPolicyForNameAlreadyExists { .. } => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::RetryPolicyNotFound(_) => self.to_string(),
            Self::RetryPolicyByNameNotFound { .. } => self.to_string(),
            Self::ConcurrentModification => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(RetryPolicyError, EnvironmentError, RetryPolicyRepoError);

pub struct RetryPolicyService {
    retry_policy_repo: Arc<dyn RetryPolicyRepo>,
    environment_service: Arc<EnvironmentService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    decisions: Decisions,
}

impl RetryPolicyService {
    pub fn new(
        retry_policy_repo: Arc<dyn RetryPolicyRepo>,
        environment_service: Arc<EnvironmentService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        decisions: Decisions,
    ) -> Self {
        Self {
            retry_policy_repo,
            environment_service,
            registry_change_notifier,
            decisions,
        }
    }

    /// The environment `environment_id`, without an access check, as the parent of a retry
    /// policy: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, RetryPolicyError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    RetryPolicyError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: RetryPolicyCreation,
        auth: &AuthCtx,
    ) -> Result<StoredRetryPolicy, RetryPolicyError> {
        let environment = self.parent_environment(environment_id).await?;
        self.decisions
            .decide_in_environment(
                auth,
                CatalogOperation::CreateRetryPolicy,
                Resource::Name(data.name.clone()),
                &environment,
                vec![retry_policy_check(
                    environment_owner(&environment),
                    Some(&data.name),
                    EnvironmentRetryPolicyVerb::Create,
                )],
                || RetryPolicyError::ParentEnvironmentNotFound(environment_id),
            )
            .await?;

        let id = RetryPolicyId::new();
        let name = data.name.clone();
        let predicate_json = predicate_json(data.predicate.0)?;
        let policy_json = policy_json(data.policy.0)?;
        let create_record = RetryPolicyCreationRecord::new(
            id,
            environment_id,
            data.name,
            data.priority,
            predicate_json,
            policy_json,
            auth.actor_account_id(),
        );

        let result = self.retry_policy_repo.create(create_record).await;

        match result {
            Ok(record) => Ok(record
                .signal_new_events_available(&self.registry_change_notifier)
                .try_into()?),
            Err(RetryPolicyRepoError::NameViolatesUniqueness) => {
                Err(RetryPolicyError::RetryPolicyForNameAlreadyExists { name })
            }
            Err(other) => Err(other.into()),
        }
    }

    pub async fn update(
        &self,
        retry_policy_id: RetryPolicyId,
        update: RetryPolicyUpdate,
        auth: &AuthCtx,
    ) -> Result<StoredRetryPolicy, RetryPolicyError> {
        let mut retry_policy = self
            .get_decided(
                retry_policy_id,
                auth,
                CatalogOperation::UpdateRetryPolicy,
                Some(EnvironmentRetryPolicyVerb::Update),
            )
            .await?;

        if update.current_revision != retry_policy.revision {
            return Err(RetryPolicyError::ConcurrentModification);
        };

        retry_policy.revision = retry_policy.revision.next()?;

        if let Some(new_priority) = update.priority {
            retry_policy.priority = new_priority;
        }

        if let Some(new_predicate) = update.predicate {
            retry_policy.predicate_json = predicate_json(new_predicate.0)?;
        }

        if let Some(new_policy) = update.policy {
            retry_policy.policy_json = policy_json(new_policy.0)?;
        }

        let audit = DeletableRevisionAuditFields::new(auth.actor_account_id().0);

        let result = self
            .retry_policy_repo
            .update(RetryPolicyRevisionRecord::from_model(retry_policy, audit))
            .await;

        match result {
            Ok(record) => Ok(record
                .signal_new_events_available(&self.registry_change_notifier)
                .try_into()?),
            Err(RetryPolicyRepoError::ConcurrentModification) => {
                Err(RetryPolicyError::ConcurrentModification)
            }
            Err(other) => Err(other.into()),
        }
    }

    pub async fn delete(
        &self,
        retry_policy_id: RetryPolicyId,
        current_revision: RetryPolicyRevision,
        auth: &AuthCtx,
    ) -> Result<StoredRetryPolicy, RetryPolicyError> {
        let mut retry_policy = self
            .get_decided(
                retry_policy_id,
                auth,
                CatalogOperation::DeleteRetryPolicy,
                Some(EnvironmentRetryPolicyVerb::Delete),
            )
            .await?;

        if retry_policy.revision != current_revision {
            return Err(RetryPolicyError::ConcurrentModification);
        }

        retry_policy.revision = current_revision.next()?;

        let audit = DeletableRevisionAuditFields::deletion(auth.actor_account_id().0);

        let result = self
            .retry_policy_repo
            .delete(RetryPolicyRevisionRecord::from_model(retry_policy, audit))
            .await;

        match result {
            Ok(record) => Ok(record
                .signal_new_events_available(&self.registry_change_notifier)
                .try_into()?),
            Err(RetryPolicyRepoError::ConcurrentModification) => {
                Err(RetryPolicyError::ConcurrentModification)
            }
            Err(other) => Err(other.into()),
        }
    }

    pub async fn get(
        &self,
        retry_policy_id: RetryPolicyId,
        auth: &AuthCtx,
    ) -> Result<StoredRetryPolicy, RetryPolicyError> {
        self.get_decided(
            retry_policy_id,
            auth,
            CatalogOperation::ViewRetryPolicy,
            None,
        )
        .await
    }

    pub async fn get_in_environment(
        &self,
        environment_id: EnvironmentId,
        name: &str,
        auth: &AuthCtx,
    ) -> Result<StoredRetryPolicy, RetryPolicyError> {
        // Today's code checks only the retry policy here, not the environment's view.
        let environment = self.parent_environment(environment_id).await?;
        let record = self
            .retry_policy_repo
            .get_for_environment_and_name(environment_id.0, name)
            .await?;
        let view = retry_policy_check(
            environment_owner(&environment),
            Some(name),
            EnvironmentRetryPolicyVerb::View,
        );
        self.decisions
            .for_target(record.is_some())
            .decide(
                auth,
                Operation::single(
                    CatalogOperation::ViewRetryPolicy,
                    Resource::Name(name.to_string()),
                    environment_target_of(&environment),
                ),
                view.clone(),
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    RetryPolicyError::RetryPolicyByNameNotFound {
                        environment_id,
                        name: name.to_string(),
                    }
                })
            })?;
        record
            .ok_or_else(|| RetryPolicyError::RetryPolicyByNameNotFound {
                environment_id,
                name: name.to_string(),
            })?
            .try_into()
            .map_err(Into::into)
    }

    pub async fn list_in_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<StoredRetryPolicy>, RetryPolicyError> {
        let environment = self.parent_environment(environment_id).await?;
        let view = environment_view_check(&environment);
        self.decisions
            .decide(auth, list_retry_policies(&environment), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    RetryPolicyError::ParentEnvironmentNotFound(environment_id)
                })
            })?;

        self.list_in_fetched_environment(&environment, auth).await
    }

    pub async fn list_in_fetched_environment(
        &self,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<Vec<StoredRetryPolicy>, RetryPolicyError> {
        let result = self.list_in_environment_unchecked(environment.id).await?;

        // Each retry policy that the listing hands out gets its own view decision on its name;
        // one that the caller may not view is left out without a record or a metric.
        let listing = list_retry_policies(environment);
        let mut visible = Vec::with_capacity(result.len());
        for retry_policy in result {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row_with_resource(
                    environment_target_of(environment),
                    Resource::Name(retry_policy.name.clone()),
                )
            });
            let view = retry_policy_check(
                environment_owner(environment),
                Some(&retry_policy.name),
                EnvironmentRetryPolicyVerb::View,
            );
            if self.decisions.decide_row(auth, row, view).await? {
                visible.push(retry_policy);
            }
        }
        Ok(visible)
    }

    pub async fn list_in_environment_unchecked(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Vec<StoredRetryPolicy>, RetryPolicyError> {
        let result = self
            .retry_policy_repo
            .get_for_environment(environment_id.0)
            .await?
            .into_iter()
            .map(|r| r.try_into())
            .collect::<Result<_, _>>()?;

        Ok(result)
    }

    /// The retry policy `retry_policy_id`, under one decision of `operation` on its name:
    /// today's view check, whose refusal is "retry policy not found", then today's check of
    /// `verb`, whose refusal keeps its error.
    async fn get_decided(
        &self,
        retry_policy_id: RetryPolicyId,
        auth: &AuthCtx,
        operation: CatalogOperation,
        verb: Option<EnvironmentRetryPolicyVerb>,
    ) -> Result<StoredRetryPolicy, RetryPolicyError> {
        let record = self
            .retry_policy_repo
            .get_by_id(retry_policy_id.0)
            .await?
            .ok_or(RetryPolicyError::RetryPolicyNotFound(retry_policy_id))?;

        let owner = environment_owner_from_retry_policy(&record);
        let target = environment_target(
            AccountId(record.owner_account_id),
            ApplicationId(record.application_id),
            EnvironmentId(record.retry_policy.environment_id),
        );
        let retry_policy: StoredRetryPolicy = record.retry_policy.try_into()?;

        let name = Some(retry_policy.name.as_str());
        let view = retry_policy_check(owner.clone(), name, EnvironmentRetryPolicyVerb::View);
        let checks = std::iter::once(view.clone())
            .chain(verb.map(|verb| retry_policy_check(owner, name, verb)))
            .collect();
        self.decisions
            .decide_checks(
                auth,
                Operation::single(operation, Resource::Name(retry_policy.name.clone()), target),
                checks,
            )
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    RetryPolicyError::RetryPolicyNotFound(retry_policy_id)
                })
            })?;

        Ok(retry_policy)
    }
}

/// The decision's operation for listing the retry policies of `environment`.
fn list_retry_policies(environment: &Environment) -> Result<Operation, OperationShapeError> {
    Operation::single(
        CatalogOperation::ListRetryPolicies,
        Resource::All,
        environment_target_of(environment),
    )
}

fn environment_owner_from_retry_policy(
    retry_policy: &RetryPolicyAuthExtRevisionRecord,
) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: AccountEmail::new(retry_policy.owner_account_email.clone()),
        application: ApplicationName(retry_policy.application_name.clone()),
        environment: EnvironmentName(retry_policy.environment_name.clone()),
    }
}

/// Today's check of `verb` on the retry policy `name` in the environment of `owner`.
pub(super) fn retry_policy_check(
    owner: EnvironmentOwnerPattern,
    name: Option<&str>,
    verb: EnvironmentRetryPolicyVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentRetryPolicy(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: name
            .map(|name| {
                EnvironmentRetryPolicyResourcePattern::Name(EnvironmentRetryPolicyName(
                    name.to_string(),
                ))
            })
            .unwrap_or(EnvironmentRetryPolicyResourcePattern::Any),
    })
}

fn predicate_json(value: serde_json::Value) -> Result<String, RetryPolicyError> {
    let predicate = serde_json::from_value::<golem_common::model::retry_policy::Predicate>(value)
        .map_err(|e| RetryPolicyError::InvalidPredicateJson(e.to_string()))?;
    serde_json::to_string(&predicate).map_err(|e| RetryPolicyError::InternalError(e.into()))
}

fn policy_json(value: serde_json::Value) -> Result<String, RetryPolicyError> {
    let policy = serde_json::from_value::<golem_common::model::retry_policy::RetryPolicy>(value)
        .map_err(|e| RetryPolicyError::InvalidPolicyJson(e.to_string()))?;
    serde_json::to_string(&policy).map_err(|e| RetryPolicyError::InternalError(e.into()))
}

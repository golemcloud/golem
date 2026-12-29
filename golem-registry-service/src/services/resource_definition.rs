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
use super::registry_change_notifier::{RegistryChangeNotifier, RequiresNotificationSignalExt};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::model::resource_definition::{
    ResourceDefinitionAuthExtRevisionRecord, ResourceDefinitionCreationArgs,
    ResourceDefinitionRepoError, ResourceDefinitionRevisionRecord,
};
use crate::repo::resource_definition::ResourceDefinitionRepo;
use crate::services::decision::{Decisions, environment_target_of, hide_refusal, refused_check};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{
    CatalogOperation, EnvironmentTarget, Operation, OperationShapeError, Resource,
    ResourceDefinitionTarget, Target,
};
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, EnvironmentResourceDefinitionName,
    EnvironmentResourceDefinitionResourcePattern, EnvironmentResourceDefinitionVerb,
    PermissionTarget,
};
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::quota::{
    ResourceDefinition, ResourceDefinitionCreation, ResourceDefinitionId,
    ResourceDefinitionRevision, ResourceDefinitionUpdate, ResourceLimit, ResourceName,
};
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::repo::RepoError;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum ResourceDefinitionError {
    #[error("Resource definition {0} not found")]
    ResourceDefinitionNotFound(ResourceDefinitionId),
    #[error("Resource definition for name {0} not found in environment")]
    ResourceDefinitionByNameNotFound(ResourceName),
    #[error("Environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Resource definition with name {0} already exists in this environment")]
    ResourceDefinitionForNameAlreadyExists(ResourceName),
    #[error("Concurrent update attempt")]
    ConcurrentUpdate,
    #[error("Limit type of a resource cannot be changed")]
    LimitTypeCannotBeChanged,
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

/// Today's check of `verb` on the resource definition `name` in the environment of `owner`.
pub(super) fn resource_definition_check(
    owner: EnvironmentOwnerPattern,
    name: Option<&ResourceName>,
    verb: EnvironmentResourceDefinitionVerb,
) -> PermissionTarget {
    PermissionTarget::EnvironmentResourceDefinition(ClassPermissionTarget {
        verb: Some(verb),
        owner,
        resource: name
            .map(|name| {
                EnvironmentResourceDefinitionResourcePattern::Name(
                    EnvironmentResourceDefinitionName(name.0.clone()),
                )
            })
            .unwrap_or(EnvironmentResourceDefinitionResourcePattern::Any),
    })
}

fn environment_owner_from_resource_definition(
    resource_definition: &ResourceDefinitionAuthExtRevisionRecord,
) -> EnvironmentOwnerPattern {
    EnvironmentOwnerPattern::Environment {
        account: AccountEmail::new(resource_definition.owner_account_email.clone()),
        application: ApplicationName(resource_definition.application_name.clone()),
        environment: EnvironmentName(resource_definition.environment_name.clone()),
    }
}

impl SafeDisplay for ResourceDefinitionError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::ResourceDefinitionNotFound(_) => self.to_string(),
            Self::ResourceDefinitionByNameNotFound(_) => self.to_string(),
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::ResourceDefinitionForNameAlreadyExists(_) => self.to_string(),
            Self::ConcurrentUpdate => self.to_string(),
            Self::LimitTypeCannotBeChanged => self.to_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    ResourceDefinitionError,
    EnvironmentError,
    ResourceDefinitionRepoError,
    RepoError
);

pub struct ResourceDefinitionService {
    environment_service: Arc<EnvironmentService>,
    resource_definition_repo: Arc<dyn ResourceDefinitionRepo>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    decisions: Decisions,
}

impl ResourceDefinitionService {
    pub fn new(
        environment_service: Arc<EnvironmentService>,
        resource_definition_repo: Arc<dyn ResourceDefinitionRepo>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        decisions: Decisions,
    ) -> Self {
        Self {
            environment_service,
            resource_definition_repo,
            registry_change_notifier,
            decisions,
        }
    }

    /// The environment `environment_id`, without an access check, as the parent of a resource
    /// definition: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, ResourceDefinitionError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(_) => {
                    ResourceDefinitionError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        data: ResourceDefinitionCreation,
        auth: &AuthCtx,
    ) -> Result<ResourceDefinition, ResourceDefinitionError> {
        let environment = self.parent_environment(environment_id).await?;
        self.decisions
            .decide_in_environment(
                auth,
                CatalogOperation::CreateResourceDefinition,
                Resource::Name(data.name.0.clone()),
                &environment,
                vec![resource_definition_check(
                    environment_owner(&environment),
                    Some(&data.name),
                    EnvironmentResourceDefinitionVerb::Create,
                )],
                || ResourceDefinitionError::ParentEnvironmentNotFound(environment_id),
            )
            .await?;

        let id = ResourceDefinitionId::new();
        let creation_args = ResourceDefinitionCreationArgs::new(
            id,
            environment_id,
            &data.limit,
            data.name.clone(),
            data.enforcement_action,
            data.unit,
            data.units,
            auth.actor_account_id(),
        )?;

        let stored_resource_definition: ResourceDefinition = self
            .resource_definition_repo
            .create(creation_args)
            .await
            .map_err(|err| match err {
                ResourceDefinitionRepoError::ConcurrentModification => {
                    ResourceDefinitionError::ConcurrentUpdate
                }
                ResourceDefinitionRepoError::ResourceDefinitionViolatesUniqueness => {
                    ResourceDefinitionError::ResourceDefinitionForNameAlreadyExists(data.name)
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier)
            .try_into()?;

        Ok(stored_resource_definition)
    }

    pub async fn update(
        &self,
        resource_definition_id: ResourceDefinitionId,
        update: ResourceDefinitionUpdate,
        auth: &AuthCtx,
    ) -> Result<ResourceDefinition, ResourceDefinitionError> {
        let mut resource_definition = self
            .get_decided(
                resource_definition_id,
                auth,
                CatalogOperation::UpdateResourceDefinition,
                Some(EnvironmentResourceDefinitionVerb::Update),
            )
            .await?;

        if update.current_revision != resource_definition.revision {
            Err(ResourceDefinitionError::ConcurrentUpdate)?
        };

        resource_definition.revision = resource_definition.revision.next()?;
        if let Some(limit) = update.limit {
            match (&resource_definition.limit, &limit) {
                (ResourceLimit::Capacity(_), ResourceLimit::Capacity(_))
                | (ResourceLimit::Concurrency(_), ResourceLimit::Concurrency(_))
                | (ResourceLimit::Rate(_), ResourceLimit::Rate(_)) => {
                    resource_definition.limit = limit;
                }
                _ => return Err(ResourceDefinitionError::LimitTypeCannotBeChanged),
            }
        };
        if let Some(enforcement_action) = update.enforcement_action {
            resource_definition.enforcement_action = enforcement_action;
        };
        if let Some(unit) = update.unit {
            resource_definition.unit = unit;
        };
        if let Some(units) = update.units {
            resource_definition.units = units;
        };

        let record = ResourceDefinitionRevisionRecord::from_model(
            resource_definition,
            DeletableRevisionAuditFields::new(auth.actor_account_id().0),
        )?;

        let stored_resource_definition: ResourceDefinition = self
            .resource_definition_repo
            .update(record)
            .await
            .map_err(|err| match err {
                ResourceDefinitionRepoError::ConcurrentModification => {
                    ResourceDefinitionError::ConcurrentUpdate
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier)
            .try_into()?;

        Ok(stored_resource_definition)
    }

    pub async fn delete(
        &self,
        resource_definition_id: ResourceDefinitionId,
        current_revision: ResourceDefinitionRevision,
        auth: &AuthCtx,
    ) -> Result<(), ResourceDefinitionError> {
        let mut resource_definition = self
            .get_decided(
                resource_definition_id,
                auth,
                CatalogOperation::DeleteResourceDefinition,
                Some(EnvironmentResourceDefinitionVerb::Delete),
            )
            .await?;

        if current_revision != resource_definition.revision {
            Err(ResourceDefinitionError::ConcurrentUpdate)?
        };

        resource_definition.revision = resource_definition.revision.next()?;

        let record = ResourceDefinitionRevisionRecord::from_model(
            resource_definition,
            DeletableRevisionAuditFields::deletion(auth.actor_account_id().0),
        )?;

        self.resource_definition_repo
            .delete(record)
            .await
            .map_err(|err| match err {
                ResourceDefinitionRepoError::ConcurrentModification => {
                    ResourceDefinitionError::ConcurrentUpdate
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier);

        Ok(())
    }

    pub async fn get(
        &self,
        resource_definition_id: ResourceDefinitionId,
        auth: &AuthCtx,
    ) -> Result<ResourceDefinition, ResourceDefinitionError> {
        self.get_decided(
            resource_definition_id,
            auth,
            CatalogOperation::ViewResourceDefinition,
            None,
        )
        .await
    }

    pub async fn get_revision(
        &self,
        resource_definition_id: ResourceDefinitionId,
        revision: ResourceDefinitionRevision,
        auth: &AuthCtx,
    ) -> Result<ResourceDefinition, ResourceDefinitionError> {
        let record = self
            .resource_definition_repo
            .get_revision(resource_definition_id.0, revision.into())
            .await?
            .filter(|record| !record.resource_definition.revision.audit.deleted)
            .ok_or_else(|| {
                ResourceDefinitionError::ResourceDefinitionNotFound(resource_definition_id)
            })?;

        self.decide_on_record(
            auth,
            CatalogOperation::ViewResourceDefinitionRevision,
            Resource::Revision(revision.get()),
            &record,
            None,
            resource_definition_id,
        )
        .await?;

        Ok(record.resource_definition.try_into()?)
    }

    pub async fn get_in_environment(
        &self,
        environment_id: EnvironmentId,
        resource_name: &ResourceName,
        auth: &AuthCtx,
    ) -> Result<ResourceDefinition, ResourceDefinitionError> {
        let environment = self.parent_environment(environment_id).await?;
        let record = self
            .resource_definition_repo
            .get_by_environment_and_name(environment_id.0, &resource_name.0)
            .await?;
        let environment_view = environment_view_check(&environment);
        let view = resource_definition_check(
            environment_owner(&environment),
            Some(resource_name),
            EnvironmentResourceDefinitionVerb::View,
        );
        self.decisions
            .for_target(record.is_some())
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::ViewResourceDefinition,
                    Resource::Name(resource_name.0.clone()),
                    environment_target_of(&environment),
                ),
                vec![environment_view.clone(), view.clone()],
            )
            .await
            .map_err(|error| match refused_check(&error) {
                Some(check) if *check == environment_view => {
                    ResourceDefinitionError::ParentEnvironmentNotFound(environment_id)
                }
                Some(check) if *check == view => {
                    ResourceDefinitionError::ResourceDefinitionByNameNotFound(resource_name.clone())
                }
                _ => error.into(),
            })?;

        let resource_definition: ResourceDefinition = record
            .ok_or_else(|| {
                ResourceDefinitionError::ResourceDefinitionByNameNotFound(resource_name.clone())
            })?
            .try_into()?;

        Ok(resource_definition)
    }

    pub async fn list_in_environment(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<ResourceDefinition>, ResourceDefinitionError> {
        let environment = self.parent_environment(environment_id).await?;
        let view = environment_view_check(&environment);
        self.decisions
            .decide(auth, list_resource_definitions(&environment), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    ResourceDefinitionError::ParentEnvironmentNotFound(environment_id)
                })
            })?;

        self.list_in_fetched_environment(&environment, auth).await
    }

    /// The resource definitions of `environment` that the caller may view. Each one that the
    /// listing hands out gets its own view decision on its name; one that the caller may not
    /// view is left out without a record or a metric.
    pub async fn list_in_fetched_environment(
        &self,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<Vec<ResourceDefinition>, ResourceDefinitionError> {
        let resource_definitions: Vec<ResourceDefinition> = self
            .resource_definition_repo
            .list_in_environment(environment.id.0)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect::<Result<_, _>>()?;

        let listing = list_resource_definitions(environment);
        let mut visible = Vec::with_capacity(resource_definitions.len());
        for resource_definition in resource_definitions {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row_with_resource(
                    environment_target_of(environment),
                    Resource::Name(resource_definition.name.0.clone()),
                )
            });
            let view = resource_definition_check(
                environment_owner(environment),
                Some(&resource_definition.name),
                EnvironmentResourceDefinitionVerb::View,
            );
            if self.decisions.decide_row(auth, row, view).await? {
                visible.push(resource_definition);
            }
        }
        Ok(visible)
    }

    /// The resource definition `resource_definition_id`, under one decision of `operation` on
    /// its name: today's view check, whose refusal is "resource definition not found", then
    /// today's check of `verb`, whose refusal keeps its error.
    async fn get_decided(
        &self,
        resource_definition_id: ResourceDefinitionId,
        auth: &AuthCtx,
        operation: CatalogOperation,
        verb: Option<EnvironmentResourceDefinitionVerb>,
    ) -> Result<ResourceDefinition, ResourceDefinitionError> {
        let record = self
            .resource_definition_repo
            .get(resource_definition_id.0)
            .await?
            .ok_or_else(|| {
                ResourceDefinitionError::ResourceDefinitionNotFound(resource_definition_id)
            })?;

        self.decide_on_record(
            auth,
            operation,
            Resource::Name(record.resource_definition.name.clone()),
            &record,
            verb,
            resource_definition_id,
        )
        .await?;

        Ok(record.resource_definition.try_into()?)
    }

    /// Decides `operation` with `resource` on the resource definition of `record`: today's view
    /// check, whose refusal is "resource definition not found", then today's check of `verb`.
    async fn decide_on_record(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        resource: Resource,
        record: &ResourceDefinitionAuthExtRevisionRecord,
        verb: Option<EnvironmentResourceDefinitionVerb>,
        resource_definition_id: ResourceDefinitionId,
    ) -> Result<(), ResourceDefinitionError> {
        let owner = environment_owner_from_resource_definition(record);
        let name = ResourceName(record.resource_definition.name.clone());
        let view = resource_definition_check(
            owner.clone(),
            Some(&name),
            EnvironmentResourceDefinitionVerb::View,
        );
        let checks = std::iter::once(view.clone())
            .chain(verb.map(|verb| resource_definition_check(owner, Some(&name), verb)))
            .collect();
        let environment = EnvironmentTarget {
            account_id: AccountId(record.owner_account_id),
            application_id: ApplicationId(record.application_id),
            environment_id: EnvironmentId(record.resource_definition.environment_id),
        };
        // A part on one revision names the definition by its ID, so that the same revision of two
        // definitions gives two targets, also when the second has the name of the deleted first.
        // Every other part names the definition as its resource.
        let target = match resource {
            Resource::Revision(_) => Target::ResourceDefinition(ResourceDefinitionTarget {
                environment,
                resource_definition_id,
                resource_name: name.clone(),
            }),
            _ => Target::Environment(environment),
        };
        self.decisions
            .decide_checks(auth, Operation::single(operation, resource, target), checks)
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    ResourceDefinitionError::ResourceDefinitionNotFound(resource_definition_id)
                })
            })?;
        Ok(())
    }
}

/// The decision's operation for listing the resource definitions of `environment`.
fn list_resource_definitions(environment: &Environment) -> Result<Operation, OperationShapeError> {
    Operation::single(
        CatalogOperation::ListResourceDefinitions,
        Resource::All,
        environment_target_of(environment),
    )
}

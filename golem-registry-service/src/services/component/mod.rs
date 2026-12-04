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

mod error;
mod utils;
mod write;

pub use self::error::ComponentError;
pub use self::write::ComponentWriteService;
use super::component_object_store::ComponentObjectStore;
use super::deployment::DeploymentService;
use super::environment::EnvironmentService;
use crate::repo::component::ComponentRepo;
use crate::repo::model::component::{ComponentAuthExtRevisionRecord, ComponentExactRevisionRecord};
use crate::services::deployment::DeploymentError;
use crate::services::environment::EnvironmentError;
use futures::stream::BoxStream;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::card::owner::ComponentOwnerPattern;
use golem_common::model::card::{
    CardId, ClassPermissionTarget, ComponentResourcePattern, ComponentVerb, PermissionTarget,
};
use golem_common::model::component::ComponentId;
use golem_common::model::component::{ComponentName, ComponentRevision};
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::diff::DIFF_MODEL_VERSION;
use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentName};
use golem_common::model::type_id::{TypeId, TypeIdKind};
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::AuthorizationError;
use golem_service_base::model::component::Component;
use std::sync::Arc;
use tracing::info;

pub struct ComponentService {
    component_repo: Arc<dyn ComponentRepo>,
    object_store: Arc<ComponentObjectStore>,
    environment_service: Arc<EnvironmentService>,
    deployment_service: Arc<DeploymentService>,
}

impl ComponentService {
    pub fn new(
        component_repo: Arc<dyn ComponentRepo>,
        object_store: Arc<ComponentObjectStore>,
        environment_service: Arc<EnvironmentService>,
        deployment_service: Arc<DeploymentService>,
    ) -> Self {
        Self {
            component_repo,
            object_store,
            environment_service,
            deployment_service,
        }
    }

    pub async fn get_staged_component(
        &self,
        component_id: ComponentId,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        info!(component_id = %component_id, "Get staged component");

        let record = self
            .component_repo
            .get_staged_by_id(component_id.0)
            .await?
            .ok_or(ComponentError::ComponentNotFound(component_id))?;

        let environment = environment_from_component_record(&record)?;

        authorize_component_permission(
            auth,
            &environment,
            &ComponentName(record.component.name.clone()),
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        )
        .map_err(|_| ComponentError::ComponentNotFound(component_id))?;

        Ok(record.try_into_model()?)
    }

    pub async fn get_deployed_component(
        &self,
        component_id: ComponentId,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        info!(component_id = %component_id, "Get deployed component");

        // Note: This is in the hot path of worker-service and worker-executor, so it might make sense to offer
        // them a specialized version that bypasses auth / fetching the environment

        let record = self
            .component_repo
            .get_deployed_by_id(component_id.0)
            .await?
            .ok_or(ComponentError::ComponentNotFound(component_id))?;

        let environment = environment_from_component_record(&record)?;

        authorize_component_permission(
            auth,
            &environment,
            &ComponentName(record.component.name.clone()),
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        )
        .map_err(|_| ComponentError::ComponentNotFound(component_id))?;

        let mut component = record.try_into_model()?;
        let type_ids = self
            .deployment_service
            .list_environment_type_ids(environment.id)
            .await?;
        component.metadata = with_environment_type_ids(&component.metadata, &type_ids);
        Ok(component)
    }

    pub async fn get_all_deployed_component_versions(
        &self,
        component_id: ComponentId,
        auth: &AuthCtx,
    ) -> Result<Vec<Component>, ComponentError> {
        info!(component_id = %component_id, "Get deployed component");

        let records = self
            .component_repo
            .get_all_deployed_by_id(component_id.0)
            .await?;

        let (environment, component_name) = if let Some(record) = records.first() {
            (
                environment_from_component_record(record)?,
                ComponentName(record.component.name.clone()),
            )
        } else {
            return Err(ComponentError::ComponentNotFound(component_id));
        };

        authorize_component_permission(
            auth,
            &environment,
            &component_name,
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        )
        .map_err(|_| ComponentError::ComponentNotFound(component_id))?;

        let mut components = records
            .into_iter()
            .map(|r| r.try_into_model())
            .collect::<Result<Vec<_>, _>>()?;
        let type_ids = self
            .deployment_service
            .list_environment_type_ids(environment.id)
            .await?;
        for component in &mut components {
            component.metadata = with_environment_type_ids(&component.metadata, &type_ids);
        }

        Ok(components)
    }

    pub async fn get_component_revision(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        let record = self
            .get_authorized_revision_record(component_id, revision, auth)
            .await?;
        if record.record.component.revision.audit.deleted {
            return Err(ComponentError::ComponentNotFound(component_id));
        }
        self.component_from_revision_record(record.record).await
    }

    pub(crate) async fn get_source_component_revision(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        let record = self
            .get_authorized_revision_record(component_id, revision, auth)
            .await?;
        if record.component_deleted_at.is_some()
            || record.record.component.revision.audit.deleted
            || record
                .latest_deletion_revision
                .is_some_and(|deleted_revision| {
                    record.record.component.revision.revision_id <= deleted_revision
                })
        {
            return Err(ComponentError::ComponentNotFound(component_id));
        }
        self.component_from_revision_record(record.record).await
    }

    /// Internal historical reads and owner attribution also accept deletion tombstones.
    pub(crate) async fn get_internal_component_revision(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        let record = self
            .get_authorized_revision_record(component_id, revision, auth)
            .await?;
        self.component_from_revision_record(record.record).await
    }

    async fn get_authorized_revision_record(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<ComponentExactRevisionRecord, ComponentError> {
        info!(component_id = %component_id, "Get component revision");

        let record = self
            .component_repo
            .get_by_id_and_revision(component_id.0, revision.into())
            .await?
            .ok_or(ComponentError::ComponentNotFound(component_id))?;

        let environment = environment_from_component_record(&record.record)?;

        authorize_component_permission(
            auth,
            &environment,
            &ComponentName(record.record.component.name.clone()),
            ComponentVerb::View,
            ComponentResourcePattern::Revision {
                revision: revision.into(),
            },
        )
        .map_err(|_| ComponentError::ComponentNotFound(component_id))?;

        Ok(record)
    }

    async fn component_from_revision_record(
        &self,
        record: ComponentAuthExtRevisionRecord,
    ) -> Result<Component, ComponentError> {
        let mut component = record.try_into_model()?;
        let type_ids = self
            .deployment_service
            .list_environment_type_ids(component.environment_id)
            .await?;
        component.metadata = with_environment_type_ids(&component.metadata, &type_ids);
        Ok(component)
    }

    /// Returns the environment of the component, also when the component or the environment is
    /// deleted.
    pub(crate) async fn get_environment_id(
        &self,
        component_id: ComponentId,
    ) -> Result<EnvironmentId, ComponentError> {
        self.component_repo
            .get_environment_id(component_id.0)
            .await?
            .map(EnvironmentId)
            .ok_or(ComponentError::ComponentNotFound(component_id))
    }

    pub async fn list_initial_permission_card_ids_by_account(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<CardId>, ComponentError> {
        Ok(self
            .component_repo
            .list_initial_permission_card_ids_by_account(account_id.0)
            .await?)
    }

    pub async fn list_staged_components(
        &self,
        environment_id: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<Vec<Component>, ComponentError> {
        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;

        self.list_staged_components_for_environment(&environment, auth)
            .await
    }

    pub async fn list_staged_components_for_environment(
        &self,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<Vec<Component>, ComponentError> {
        info!(environment_id = %environment.id, "Get staged components");

        let result: Vec<Component> = self
            .component_repo
            .list_staged(environment.id.0)
            .await?
            .into_iter()
            .map(|r| {
                r.try_into_model(
                    environment.application_id,
                    environment.owner_account_id,
                    environment.owner_account_email.clone(),
                    environment.application_name.clone(),
                    environment.name.clone(),
                )
            })
            .collect::<Result<_, _>>()?;

        Ok(result
            .into_iter()
            .filter(|component: &Component| {
                authorize_component_permission(
                    auth,
                    environment,
                    &component.component_name,
                    ComponentVerb::View,
                    ComponentResourcePattern::Any,
                )
                .is_ok()
            })
            .collect())
    }

    pub async fn get_staged_component_by_name(
        &self,
        environment_id: EnvironmentId,
        component_name: &ComponentName,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        info!(
            environment_id = %environment_id,
            component_name = %component_name,
            "Get staged component"
        );

        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;

        authorize_component_permission(
            auth,
            &environment,
            component_name,
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        )
        .map_err(|_| ComponentError::ComponentByNameNotFound(component_name.clone()))?;

        let record = self
            .component_repo
            .get_staged_by_name(environment_id.0, &component_name.0)
            .await?
            .ok_or(ComponentError::ComponentByNameNotFound(
                component_name.clone(),
            ))?;

        Ok(record.try_into_model(
            environment.application_id,
            environment.owner_account_id,
            environment.owner_account_email,
            environment.application_name,
            environment.name,
        )?)
    }

    pub async fn get_deployed_component_by_name(
        &self,
        environment_id: EnvironmentId,
        component_name: &ComponentName,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        info!(
            environment_id = %environment_id,
            component_name = %component_name,
            "Get deployed component"
        );

        let environment = self
            .environment_service
            .get(environment_id, false, auth)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })?;

        authorize_component_permission(
            auth,
            &environment,
            component_name,
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        )
        .map_err(|_| ComponentError::ComponentByNameNotFound(component_name.clone()))?;

        let record = self
            .component_repo
            .get_deployed_by_name(environment_id.0, &component_name.0)
            .await?
            .ok_or(ComponentError::ComponentByNameNotFound(
                component_name.clone(),
            ))?;

        let converted = record.try_into_model(
            environment.application_id,
            environment.owner_account_id,
            environment.owner_account_email,
            environment.application_name,
            environment.name,
        )?;

        Ok(converted)
    }

    pub async fn list_deployment_components(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        auth: &AuthCtx,
    ) -> Result<Vec<Component>, ComponentError> {
        info!(
            environment_id = %environment_id,
            deployment_revision = %deployment_revision.to_string(),
            "Get deployment components"
        );

        let (_, environment) = self
            .deployment_service
            .get_deployment_and_environment(environment_id, deployment_revision, auth)
            .await
            .map_err(|err| match err {
                DeploymentError::ParentEnvironmentNotFound(environment_id) => {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                }
                DeploymentError::DeploymentNotFound(deployment_revision) => {
                    ComponentError::DeploymentRevisionNotFound(deployment_revision)
                }
                other => other.into(),
            })?;

        let result: Vec<Component> = self
            .component_repo
            .list_by_deployment(environment_id.0, deployment_revision.into())
            .await?
            .into_iter()
            .map(|r| {
                r.try_into_model(
                    environment.application_id,
                    environment.owner_account_id,
                    environment.owner_account_email.clone(),
                    environment.application_name.clone(),
                    environment.name.clone(),
                )
            })
            .collect::<Result<_, _>>()?;

        Ok(result
            .into_iter()
            .filter(|component: &Component| {
                authorize_component_permission(
                    auth,
                    &environment,
                    &component.component_name,
                    ComponentVerb::View,
                    ComponentResourcePattern::Any,
                )
                .is_ok()
            })
            .collect())
    }

    pub async fn get_deployment_component_by_name(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        component_name: &ComponentName,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        info!(
            environment_id = %environment_id,
            deployment_revision = %deployment_revision,
            component_name = %component_name,
            "Get deployed component"
        );

        let (_, environment) = self
            .deployment_service
            .get_deployment_and_environment(environment_id, deployment_revision, auth)
            .await
            .map_err(|err| match err {
                DeploymentError::ParentEnvironmentNotFound(environment_id) => {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                }
                DeploymentError::DeploymentNotFound(deployment_revision) => {
                    ComponentError::DeploymentRevisionNotFound(deployment_revision)
                }
                other => other.into(),
            })?;

        authorize_component_permission(
            auth,
            &environment,
            component_name,
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        )
        .map_err(|_| ComponentError::ComponentByNameNotFound(component_name.clone()))?;

        let record = self
            .component_repo
            .get_by_deployment_and_name(
                environment_id.0,
                deployment_revision.into(),
                &component_name.0,
            )
            .await?
            .ok_or(ComponentError::ComponentByNameNotFound(
                component_name.clone(),
            ))?;

        Ok(record.try_into_model(
            environment.application_id,
            environment.owner_account_id,
            environment.owner_account_email,
            environment.application_name,
            environment.name,
        )?)
    }

    pub async fn download_component_wasm(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, anyhow::Error>>, ComponentError> {
        let component = self
            .get_component_revision(component_id, revision, auth)
            .await?;
        self.download_revision_wasm(component).await
    }

    pub(crate) async fn download_internal_component_wasm(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, anyhow::Error>>, ComponentError> {
        let component = self
            .get_internal_component_revision(component_id, revision, auth)
            .await?;
        self.download_revision_wasm(component).await
    }

    async fn download_revision_wasm(
        &self,
        component: Component,
    ) -> Result<BoxStream<'static, Result<Vec<u8>, anyhow::Error>>, ComponentError> {
        // A revision whose binary the store no longer holds is not found: every later download
        // gets the same answer, so a caller must not retry it.
        self.object_store
            .get_stream(component.account_id, &component.object_store_key)
            .await?
            .ok_or(ComponentError::ComponentNotFound(component.id))
    }
}

fn with_environment_type_ids(
    metadata: &ComponentMetadata,
    type_ids: &[(TypeIdKind, String, TypeId)],
) -> ComponentMetadata {
    let mut agent_type_ids = std::collections::BTreeMap::new();
    let mut tool_type_ids = std::collections::BTreeMap::new();
    for (kind, name, id) in type_ids {
        match kind {
            TypeIdKind::AgentType => {
                if let Some(agent) = metadata
                    .agent_types()
                    .iter()
                    .find(|agent| agent.type_name.0 == *name)
                {
                    agent_type_ids.insert(agent.type_name.clone(), *id);
                }
            }
            TypeIdKind::Tool => {
                if let Some(tool) = metadata.tools().keys().find(|tool| tool.as_str() == name) {
                    tool_type_ids.insert(tool.clone(), *id);
                }
            }
        }
    }
    metadata.with_type_ids(agent_type_ids, tool_type_ids)
}

fn authorize_component_permission(
    auth: &AuthCtx,
    environment: &Environment,
    component_name: &ComponentName,
    verb: ComponentVerb,
    resource: ComponentResourcePattern,
) -> Result<(), AuthorizationError> {
    auth.authorize_permission(&PermissionTarget::Component(ClassPermissionTarget {
        verb: Some(verb),
        owner: ComponentOwnerPattern::Component {
            account: environment.owner_account_email.clone(),
            application: environment.application_name.clone(),
            environment: environment.name.clone(),
            component: component_name.clone(),
        },
        resource,
    }))
}

pub(super) fn environment_from_component_record(
    record: &ComponentAuthExtRevisionRecord,
) -> Result<Environment, ComponentError> {
    Ok(Environment {
        id: EnvironmentId(record.component.environment_id),
        revision: record.environment_revision_id.try_into()?,
        application_id: ApplicationId(record.application_id),
        application_name: ApplicationName(record.application_name.clone()),
        name: EnvironmentName(record.environment_name.clone()),
        diff_model_version: DIFF_MODEL_VERSION,
        compatibility_check: record.environment_compatibility_check,
        tool_compatibility_mode: crate::repo::model::deployment::compatibility_mode(
            &record.environment_tool_compatibility_mode,
        )
        .map_err(anyhow::Error::new)?,
        version_check: record.environment_version_check,
        security_overrides: record.environment_security_overrides,
        // The component lookups find components of live environments only.
        deleted: false,
        restore_deadline: None,
        owner_account_id: AccountId(record.owner_account_id),
        owner_account_email: AccountEmail::new(record.owner_account_email.clone()),
        current_deployment: None,
    })
}

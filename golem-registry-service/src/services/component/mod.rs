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
use crate::services::decision::{
    Decisions, component_target, environment_target_of, hide_refusal, refused_check,
};
use crate::services::deployment::DeploymentError;
use crate::services::environment::{EnvironmentError, environment_view_check};
use futures::stream::BoxStream;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::authority::{CatalogOperation, Operation, OperationShapeError, Resource};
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
use golem_service_base::model::component::Component;
use std::sync::Arc;
use tracing::info;

pub struct ComponentService {
    component_repo: Arc<dyn ComponentRepo>,
    object_store: Arc<ComponentObjectStore>,
    environment_service: Arc<EnvironmentService>,
    deployment_service: Arc<DeploymentService>,
    decisions: Decisions,
}

impl ComponentService {
    pub fn new(
        component_repo: Arc<dyn ComponentRepo>,
        object_store: Arc<ComponentObjectStore>,
        environment_service: Arc<EnvironmentService>,
        deployment_service: Arc<DeploymentService>,
        decisions: Decisions,
    ) -> Self {
        Self {
            component_repo,
            object_store,
            environment_service,
            deployment_service,
            decisions,
        }
    }

    /// Decides `operation` with `resource` on the component `component_name` of `environment`,
    /// from today's view check of the component with `resource_pattern`, whose refusal is
    /// `not_found`.
    #[allow(clippy::too_many_arguments)]
    async fn decide_component_view(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        resource: Resource,
        environment: &Environment,
        component_name: &ComponentName,
        resource_pattern: ComponentResourcePattern,
        not_found: impl FnOnce() -> ComponentError,
    ) -> Result<(), ComponentError> {
        let view = component_check(
            environment,
            component_name,
            ComponentVerb::View,
            resource_pattern,
        );
        self.decisions
            .decide(
                auth,
                Operation::single(
                    operation,
                    resource,
                    component_target(environment, component_name),
                ),
                view.clone(),
            )
            .await
            .map_err(|error| hide_refusal(error, &view, not_found))?;
        Ok(())
    }

    /// The environment `environment_id`, without an access check, as the parent of a component
    /// read: a missing environment is "parent environment not found".
    async fn parent_environment(
        &self,
        environment_id: EnvironmentId,
    ) -> Result<Environment, ComponentError> {
        self.environment_service
            .get_unchecked(environment_id)
            .await
            .map_err(|err| match err {
                EnvironmentError::EnvironmentNotFound(environment_id) => {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                }
                other => other.into(),
            })
    }

    /// Decides reading the component `component_name` by its name in the environment
    /// `environment_id`: today's view check of the environment, whose refusal is "parent
    /// environment not found", then today's view check of the component, whose refusal is
    /// "component not found". `found` tells whether the component exists (see
    /// [`Decisions::for_target`]). Returns the environment.
    async fn decide_component_by_name(
        &self,
        environment_id: EnvironmentId,
        component_name: &ComponentName,
        auth: &AuthCtx,
        found: bool,
    ) -> Result<Environment, ComponentError> {
        let environment = self.parent_environment(environment_id).await?;
        let environment_view = environment_view_check(&environment);
        let view = component_check(
            &environment,
            component_name,
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        );
        self.decisions
            .for_target(found)
            .decide_checks(
                auth,
                Operation::single(
                    CatalogOperation::ViewComponent,
                    Resource::None,
                    component_target(&environment, component_name),
                ),
                vec![environment_view.clone(), view.clone()],
            )
            .await
            .map_err(|error| {
                if refused_check(&error) == Some(&environment_view) {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                } else {
                    hide_refusal(error, &view, || {
                        ComponentError::ComponentByNameNotFound(component_name.clone())
                    })
                }
            })?;
        Ok(environment)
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

        self.decide_component_view(
            auth,
            CatalogOperation::ViewComponent,
            Resource::None,
            &environment,
            &ComponentName(record.component.name.clone()),
            ComponentResourcePattern::Any,
            || ComponentError::ComponentNotFound(component_id),
        )
        .await?;

        Ok(record.try_into_model()?)
    }

    pub async fn get_deployed_component(
        &self,
        component_id: ComponentId,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        info!(component_id = %component_id, "Get deployed component");

        // The worker service and the worker executor read deployed components over gRPC, which
        // passes `AuthCtx::System`: the read makes no decision and writes no audit record. Any
        // other caller gets one `view-component` decision.

        let record = self
            .component_repo
            .get_deployed_by_id(component_id.0)
            .await?
            .ok_or(ComponentError::ComponentNotFound(component_id))?;

        let environment = environment_from_component_record(&record)?;

        self.decide_component_view(
            auth,
            CatalogOperation::ViewComponent,
            Resource::None,
            &environment,
            &ComponentName(record.component.name.clone()),
            ComponentResourcePattern::Any,
            || ComponentError::ComponentNotFound(component_id),
        )
        .await?;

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

        self.decide_component_view(
            auth,
            CatalogOperation::ViewComponent,
            Resource::None,
            &environment,
            &component_name,
            ComponentResourcePattern::Any,
            || ComponentError::ComponentNotFound(component_id),
        )
        .await?;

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

    pub(crate) async fn executable_revision(
        &self,
        component: &Component,
    ) -> Result<ComponentRevision, ComponentError> {
        let revision = self
            .component_repo
            .find_executable_revision(component.id.0, component.revision.into())
            .await?
            .ok_or(ComponentError::ComponentNotFound(component.id))?;
        Ok(revision.try_into()?)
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
        self.live_component_from_revision_record(component_id, record)
            .await
    }

    /// The live revision of an oplog processor that a plugin registration names. The read is
    /// part of the registration, so it makes today's view check of the revision without an audit
    /// record. A revision that the caller may not view is "not found".
    pub(crate) async fn get_plugin_source_component_revision(
        &self,
        component_id: ComponentId,
        revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        let record = self
            .component_repo
            .get_by_id_and_revision(component_id.0, revision.into())
            .await?
            .ok_or(ComponentError::ComponentNotFound(component_id))?;
        let environment = environment_from_component_record(&record.record)?;
        auth.authorize_permission(&component_check(
            &environment,
            &ComponentName(record.record.component.name.clone()),
            ComponentVerb::View,
            ComponentResourcePattern::Revision {
                revision: revision.into(),
            },
        ))
        .map_err(|_| ComponentError::ComponentNotFound(component_id))?;
        self.live_component_from_revision_record(component_id, record)
            .await
    }

    /// The component of `record`, or "not found" when the component or the revision is deleted.
    async fn live_component_from_revision_record(
        &self,
        component_id: ComponentId,
        record: ComponentExactRevisionRecord,
    ) -> Result<Component, ComponentError> {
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

        self.decide_component_view(
            auth,
            CatalogOperation::ViewComponentRevision,
            Resource::Revision(revision.get()),
            &environment,
            &ComponentName(record.record.component.name.clone()),
            ComponentResourcePattern::Revision {
                revision: revision.into(),
            },
            || ComponentError::ComponentNotFound(component_id),
        )
        .await?;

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
        let environment = self.parent_environment(environment_id).await?;
        let view = environment_view_check(&environment);
        self.decisions
            .decide(auth, list_components(&environment), view.clone())
            .await
            .map_err(|error| {
                hide_refusal(error, &view, || {
                    ComponentError::ParentEnvironmentNotFound(environment_id)
                })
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

        self.visible_components(environment, result, auth).await
    }

    /// The components of a listing in `environment` that the caller may view. Each one that the
    /// listing hands out gets its own view decision; one that the caller may not view is left
    /// out without a record or a metric.
    async fn visible_components(
        &self,
        environment: &Environment,
        components: Vec<Component>,
        auth: &AuthCtx,
    ) -> Result<Vec<Component>, ComponentError> {
        let listing = list_components(environment);
        let mut visible = Vec::with_capacity(components.len());
        for component in components {
            let row = listing.as_ref().map_err(Clone::clone).and_then(|listing| {
                listing.row(component_target(environment, &component.component_name))
            });
            let view = component_check(
                environment,
                &component.component_name,
                ComponentVerb::View,
                ComponentResourcePattern::Any,
            );
            if self.decisions.decide_row(auth, row, view).await? {
                visible.push(component);
            }
        }
        Ok(visible)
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

        let record = self
            .component_repo
            .get_staged_by_name(environment_id.0, &component_name.0)
            .await?;
        let environment = self
            .decide_component_by_name(environment_id, component_name, auth, record.is_some())
            .await?;
        let record = record.ok_or(ComponentError::ComponentByNameNotFound(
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

        let record = self
            .component_repo
            .get_deployed_by_name(environment_id.0, &component_name.0)
            .await?;
        let environment = self
            .decide_component_by_name(environment_id, component_name, auth, record.is_some())
            .await?;
        let record = record.ok_or(ComponentError::ComponentByNameNotFound(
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
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                true,
                list_components,
                |_| vec![],
            )
            .await
            .map_err(deployment_error)?;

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

        self.visible_components(&environment, result, auth).await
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

        let record = self
            .component_repo
            .get_by_deployment_and_name(
                environment_id.0,
                deployment_revision.into(),
                &component_name.0,
            )
            .await?;
        let (_, environment) = self
            .deployment_service
            .decide_on_deployment(
                environment_id,
                deployment_revision,
                auth,
                record.is_some(),
                |environment| {
                    Operation::single(
                        CatalogOperation::ViewComponent,
                        Resource::None,
                        component_target(environment, component_name),
                    )
                },
                |environment| {
                    vec![component_check(
                        environment,
                        component_name,
                        ComponentVerb::View,
                        ComponentResourcePattern::Any,
                    )]
                },
            )
            .await
            .map_err(|err| match err {
                // The deployment's own checks are hidden already, so a refusal here is the
                // component's view.
                DeploymentError::Unauthorized(error) if refused_check(&error).is_some() => {
                    ComponentError::ComponentByNameNotFound(component_name.clone())
                }
                other => deployment_error(other),
            })?;

        let record = record.ok_or(ComponentError::ComponentByNameNotFound(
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

/// Today's check of `verb` on the component `component_name` of `environment`.
pub(crate) fn component_check(
    environment: &Environment,
    component_name: &ComponentName,
    verb: ComponentVerb,
    resource: ComponentResourcePattern,
) -> PermissionTarget {
    PermissionTarget::Component(ClassPermissionTarget {
        verb: Some(verb),
        owner: ComponentOwnerPattern::Component {
            account: environment.owner_account_email.clone(),
            application: environment.application_name.clone(),
            environment: environment.name.clone(),
            component: component_name.clone(),
        },
        resource,
    })
}

/// The decision's operation for listing the components of `environment`.
fn list_components(environment: &Environment) -> Result<Operation, OperationShapeError> {
    Operation::single(
        CatalogOperation::ListComponents,
        Resource::None,
        environment_target_of(environment),
    )
}

/// The error of a deployment read as the component's.
fn deployment_error(error: DeploymentError) -> ComponentError {
    match error {
        DeploymentError::ParentEnvironmentNotFound(environment_id) => {
            ComponentError::ParentEnvironmentNotFound(environment_id)
        }
        DeploymentError::DeploymentNotFound(deployment_revision) => {
            ComponentError::DeploymentRevisionNotFound(deployment_revision)
        }
        DeploymentError::Unauthorized(error) => ComponentError::Unauthorized(error),
        other => other.into(),
    }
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
        owner_account_id: AccountId(record.owner_account_id),
        owner_account_email: AccountEmail::new(record.owner_account_email.clone()),
        current_deployment: None,
    })
}

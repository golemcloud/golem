// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source Available License v1.1 (the "License");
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

use super::card::CardRepoError;
use super::deployment::DeployRepoError;
use crate::repo::model::audit::{AuditFields, DeletableRevisionAuditFields};
use crate::repo::model::hash::SqlBlake3Hash;
use anyhow::anyhow;
use golem_common::error_forwarding;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::application::ApplicationId;
use golem_common::model::application::ApplicationName;
use golem_common::model::component::ComponentId;
use golem_common::model::component::{ComponentName, ComponentPackageMetadata, ComponentRevision};
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::deployment::DeploymentPlanComponentEntry;
use golem_common::model::diff::{self, Hashable};
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_service_base::model::component::Component;
use golem_service_base::repo::Blob;
use golem_service_base::repo::NumericU64;
use golem_service_base::repo::RepoError;
use golem_service_base::repo::SqlDateTime;
use sqlx::FromRow;
use sqlx::types::Json;
use std::fmt::Debug;
use uuid::Uuid;

use golem_common::base_model::json::NormalizedJsonValue;
use golem_common::model::diff::AgentTypeProvisionConfig;

#[derive(Debug, thiserror::Error)]
pub enum ComponentRepoError {
    #[error("There is already a component with this name in the environment")]
    ComponentViolatesUniqueness,
    #[error("Concurrent modification")]
    ConcurrentModification,
    #[error("Component is referenced by a tool release or deployment snapshot")]
    ComponentSourceInUse,
    #[error("Version already exists: {version}")]
    VersionAlreadyExists { version: String },
    #[error(transparent)]
    CardRepoError(CardRepoError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

error_forwarding!(ComponentRepoError, RepoError);

impl From<CardRepoError> for ComponentRepoError {
    fn from(value: CardRepoError) -> Self {
        match value {
            CardRepoError::CardTreeChangedDuringDelete | CardRepoError::ConcurrentModification => {
                Self::ConcurrentModification
            }
            other => Self::CardRepoError(other),
        }
    }
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct ComponentRecord {
    pub component_id: Uuid,
    pub name: String,
    pub environment_id: Uuid,
    #[sqlx(flatten)]
    pub audit: AuditFields,
    pub current_revision_id: i64,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct ComponentRevisionRecord {
    pub component_id: Uuid,
    pub revision_id: i64,
    pub hash: SqlBlake3Hash, // NOTE: set by repo during insert
    #[sqlx(flatten)]
    pub audit: DeletableRevisionAuditFields,
    pub size: NumericU64,
    pub metadata: Blob<ComponentMetadata>,
    pub object_store_key: String,
    pub binary_hash: SqlBlake3Hash, // NOTE: expected to be provided by service-layer
    pub package_metadata: Option<Json<ComponentPackageMetadata>>,
}

impl ComponentRevisionRecord {
    pub(in crate::repo) fn for_recreation(
        mut self,
        component_id: Uuid,
        revision_id: i64,
    ) -> Result<Self, ComponentRepoError> {
        let revision: ComponentRevision = revision_id.try_into()?;
        let next_revision_id = revision.next()?.into();

        self.component_id = component_id;
        self.revision_id = next_revision_id;

        Ok(self)
    }

    pub fn creation(
        component_id: ComponentId,
        component_size: u64,
        metadata: ComponentMetadata,
        wasm_hash: diff::Hash,
        package_metadata: Option<ComponentPackageMetadata>,
        object_store_key: String,
        actor: AccountId,
    ) -> Self {
        let component_id = component_id.0;
        let revision_id: i64 = ComponentRevision::INITIAL.into();

        Self {
            component_id,
            revision_id,
            hash: SqlBlake3Hash::empty(),
            audit: DeletableRevisionAuditFields::new(actor.0),
            size: component_size.into(),
            metadata: Blob::new(metadata),
            object_store_key,
            binary_hash: wasm_hash.into(),
            package_metadata: package_metadata.map(Json),
        }
    }

    pub fn from_model(value: Component, actor: AccountId) -> Self {
        let component_id = value.id.0;
        let revision_id: i64 = value.revision.into();

        Self {
            component_id,
            revision_id,
            size: value.component_size.into(),
            metadata: Blob::new(value.metadata),
            hash: SqlBlake3Hash::empty(),
            audit: DeletableRevisionAuditFields::new(actor.0),
            object_store_key: value.object_store_key,
            binary_hash: value.wasm_hash.into(),
            package_metadata: value.package_metadata.map(Json),
        }
    }

    pub fn deletion(
        created_by: Uuid,
        component_id: Uuid,
        revision_id: i64,
    ) -> Result<Self, ComponentRepoError> {
        let mut value = Self {
            component_id,
            revision_id,
            hash: SqlBlake3Hash::empty(),
            audit: DeletableRevisionAuditFields::deletion(created_by),
            size: 0.into(),
            metadata: Blob::new(ComponentMetadata::default()),
            object_store_key: "".to_string(),
            binary_hash: SqlBlake3Hash::empty(),
            package_metadata: None,
        };
        value.update_hash()?;
        Ok(value)
    }

    pub fn to_diffable(&self) -> Result<diff::Component, diff::DiffError> {
        let metadata = self.metadata.value();
        let provision = metadata.component_provision_config();
        let component_config = diff::ComponentConfig {
            schema: metadata.config_schema().clone(),
            initial_permissions: diff::AgentTypeInitialPermission {
                lower_positive: provision.initial_permissions.lower_positive.clone(),
                lower_negative: provision.initial_permissions.lower_negative.clone(),
                upper_positive: provision.initial_permissions.upper_positive.clone(),
                upper_negative: provision.initial_permissions.upper_negative.clone(),
            },
            config: provision
                .config
                .iter()
                .map(|entry| {
                    Ok((entry.path.join("."), NormalizedJsonValue::new(
                    golem_schema::schema::render::to_json_value(
                        entry.value.graph(), entry.value.root_type(), entry.value.value()
                    ).map_err(|reason| diff::DiffError::TypedConfigJsonConversion {
                        operation: "component revision to_diffable component config conversion",
                        path: entry.path.join("."), reason: reason.to_string(),
                    })?
                )))
                })
                .collect::<Result<_, _>>()?,
            env: provision.env.clone(),
            files_by_path: provision
                .files
                .iter()
                .map(|file| {
                    (
                        file.path.to_abs_string(),
                        diff::AgentFile {
                            hash: file.content_hash.0,
                            permissions: file.permissions,
                        }
                        .into(),
                    )
                })
                .collect(),
            plugins_by_installation_name: provision
                .plugins
                .iter()
                .map(|plugin| {
                    (
                        plugin.installation_name.clone(),
                        diff::PluginInstallation {
                            installation_name: plugin.installation_name.clone(),
                            priority: plugin.priority.0,
                            name: plugin.plugin_name.clone(),
                            version: plugin.plugin_version.clone(),
                            grant_id: plugin.environment_plugin_grant_id.0,
                            parameters: plugin.parameters.clone(),
                        },
                    )
                })
                .collect(),
        }
        .into();
        let agent_type_provision_configs =
            self.metadata
                .value()
                .agent_type_provision_configs()
                .iter()
                .map(|(name, config)| {
                    let state =
                        AgentTypeProvisionConfig {
                            env: config.env.clone(),
                            config: config
                                .config
                                .iter()
                                .map(|e| {
                                    Ok((
                                        e.path.join("."),
                                        NormalizedJsonValue::new(
                                            golem_schema::schema::render::to_json_value(
                                                e.value.graph(),
                                                e.value.root_type(),
                                                e.value.value(),
                                            )
                                            .map_err(|reason| {
                                                diff::DiffError::TypedConfigJsonConversion {
                                                    operation:
                                                        "component revision to_diffable config entry conversion",
                                                    path: e.path.join("."),
                                                    reason: reason.to_string(),
                                                }
                                            })?,
                                        ),
                                    ))
                                })
                                .collect::<Result<_, _>>()?,
                            files_by_path: config
                                .files
                                .iter()
                                .map(|file| {
                                    (
                                        file.path.to_abs_string(),
                                        diff::AgentFile {
                                            hash: file.content_hash.0,
                                            permissions: file.permissions,
                                        }
                                        .into(),
                                    )
                                })
                                .collect(),
                            plugins_by_installation_name: config
                                .plugins
                                .iter()
                                .map(|plugin| {
                                    (
                                        plugin.installation_name.clone(),
                                        diff::PluginInstallation {
                                            installation_name: plugin.installation_name.clone(),
                                            priority: plugin.priority.0,
                                            name: plugin.plugin_name.clone(),
                                            version: plugin.plugin_version.clone(),
                                            grant_id: plugin.environment_plugin_grant_id.0,
                                            parameters: plugin.parameters.clone(),
                                        },
                                    )
                                })
                                .collect(),
                            initial_permissions: self
                                .metadata
                                .value()
                                .agent_type_initial_permission_card(name)
                                .map(|card| diff::AgentTypeInitialPermission {
                                    lower_positive: card.lower_positive.clone(),
                                    lower_negative: card.lower_negative.clone(),
                                    upper_positive: card.upper_positive.clone(),
                                    upper_negative: card.upper_negative.clone(),
                                })
                                .unwrap_or_else(|| diff::AgentTypeInitialPermission {
                                    lower_positive: Vec::new(),
                                    lower_negative: Vec::new(),
                                    upper_positive: Vec::new(),
                                    upper_negative: Vec::new(),
                                }),
                        };
                    Ok((name.0.clone(), state.into()))
                })
                .collect::<Result<_, _>>()?;

        let tool_deployment_configs = self
            .metadata
            .value()
            .tools()
            .iter()
            .map(|(name, metadata)| {
                (
                    name.as_str().to_string(),
                    diff::ToolDeploymentConfig {
                        definition: metadata.definition.clone(),
                        config: metadata.provision.config.clone(),
                        env: metadata.provision.env.clone(),
                        files_by_path: metadata
                            .provision
                            .files
                            .iter()
                            .map(|file| {
                                (
                                    file.path.to_abs_string(),
                                    diff::AgentFile {
                                        hash: file.content_hash.0,
                                        permissions: file.permissions,
                                    }
                                    .into(),
                                )
                            })
                            .collect(),
                        plugins_by_installation_name: metadata
                            .provision
                            .plugins
                            .iter()
                            .map(|plugin| {
                                (
                                    plugin.installation_name.clone(),
                                    diff::PluginInstallation {
                                        installation_name: plugin.installation_name.clone(),
                                        priority: plugin.priority.0,
                                        name: plugin.plugin_name.clone(),
                                        version: plugin.plugin_version.clone(),
                                        grant_id: plugin.environment_plugin_grant_id.0,
                                        parameters: plugin.parameters.clone(),
                                    },
                                )
                            })
                            .collect(),
                        environment_binding: metadata.environment_binding.clone(),
                        component_bindings: metadata
                            .component_bindings
                            .iter()
                            .map(|(component_name, binding)| {
                                (component_name.0.clone(), binding.clone())
                            })
                            .collect(),
                        agent_bindings: metadata
                            .agent_bindings
                            .iter()
                            .map(|(agent_name, binding)| (agent_name.0.clone(), binding.clone()))
                            .collect(),
                    }
                    .into(),
                )
            })
            .collect();

        Ok(diff::Component {
            wasm_hash: self.binary_hash.into(),
            package_metadata: self
                .package_metadata
                .as_ref()
                .map(|metadata| metadata.0.clone()),
            agent_types: self
                .metadata
                .value()
                .agent_types()
                .iter()
                .map(|agent_type| (agent_type.type_name.0.clone(), agent_type.clone().into()))
                .collect(),
            component_config,
            agent_type_provision_configs,
            tool_deployment_configs,
            tool_middleware_deployment_configs: self
                .metadata
                .value()
                .tool_middlewares()
                .iter()
                .map(|(name, metadata)| {
                    (
                        name.to_string(),
                        diff::ToolMiddlewareDeploymentConfig {
                            definition: metadata.definition.clone(),
                            config: metadata.provision.config.clone(),
                            env: metadata.provision.env.clone(),
                            files_by_path: metadata
                                .provision
                                .files
                                .iter()
                                .map(|file| {
                                    (
                                        file.path.to_abs_string(),
                                        diff::AgentFile {
                                            hash: file.content_hash.0,
                                            permissions: file.permissions,
                                        }
                                        .into(),
                                    )
                                })
                                .collect(),
                            plugins_by_installation_name: metadata
                                .provision
                                .plugins
                                .iter()
                                .map(|plugin| {
                                    (
                                        plugin.installation_name.clone(),
                                        diff::PluginInstallation {
                                            installation_name: plugin.installation_name.clone(),
                                            priority: plugin.priority.0,
                                            name: plugin.plugin_name.clone(),
                                            version: plugin.plugin_version.clone(),
                                            grant_id: plugin.environment_plugin_grant_id.0,
                                            parameters: plugin.parameters.clone(),
                                        },
                                    )
                                })
                                .collect(),
                        }
                        .into(),
                    )
                })
                .collect(),
        })
    }

    pub fn update_hash(&mut self) -> Result<(), ComponentRepoError> {
        self.hash = self
            .to_diffable()
            .map_err(|err| ComponentRepoError::InternalError(anyhow!(err)))?
            .hash()
            .map_err(|err| ComponentRepoError::InternalError(anyhow!(err)))?
            .into();
        Ok(())
    }

    pub fn with_updated_hash(mut self) -> Result<Self, ComponentRepoError> {
        self.update_hash()?;
        Ok(self)
    }
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct ComponentExtRevisionRecord {
    pub name: String,
    pub environment_id: Uuid,
    #[sqlx(flatten)]
    pub revision: ComponentRevisionRecord,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct ComponentAuthExtRevisionRecord {
    #[sqlx(flatten)]
    pub component: ComponentExtRevisionRecord,

    pub application_id: Uuid,
    pub application_name: String,
    pub owner_account_id: Uuid,
    pub owner_account_email: String,
    pub environment_name: String,
    pub environment_revision_id: i64,
    pub environment_compatibility_check: bool,
    pub environment_tool_compatibility_mode: String,
    pub environment_version_check: bool,
    pub environment_security_overrides: bool,
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct ComponentExactRevisionRecord {
    #[sqlx(flatten)]
    pub record: ComponentAuthExtRevisionRecord,
    pub component_deleted_at: Option<SqlDateTime>,
    pub latest_deletion_revision: Option<i64>,
}

impl ComponentAuthExtRevisionRecord {
    pub fn try_into_model(self) -> Result<Component, RepoError> {
        let Self {
            component,
            application_id,
            application_name,
            owner_account_id,
            owner_account_email,
            environment_name,
            ..
        } = self;

        component.try_into_model(
            ApplicationId(application_id),
            AccountId(owner_account_id),
            AccountEmail::new(owner_account_email),
            ApplicationName(application_name),
            EnvironmentName(environment_name),
        )
    }
}

impl ComponentExtRevisionRecord {
    pub fn try_into_model(
        self,
        application_id: ApplicationId,
        account_id: AccountId,
        account_email: AccountEmail,
        application_name: ApplicationName,
        environment_name: EnvironmentName,
    ) -> Result<Component, RepoError> {
        Ok(Component {
            id: ComponentId(self.revision.component_id),
            revision: self.revision.revision_id.try_into()?,
            environment_id: EnvironmentId(self.environment_id),
            application_id,
            account_id,
            account_email,
            application_name,
            environment_name,
            component_name: ComponentName(self.name),
            component_size: self.revision.size.into(),
            metadata: self.revision.metadata.into_value(),
            created_at: self.revision.audit.created_at.into(),
            object_store_key: self.revision.object_store_key,
            wasm_hash: self.revision.binary_hash.into(),
            package_metadata: self.revision.package_metadata.map(|metadata| metadata.0),
            hash: self.revision.hash.into(),
        })
    }
}

#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct ComponentRevisionIdentityRecord {
    pub component_id: Uuid,
    pub name: String,
    pub revision_id: i64,
    pub hash: SqlBlake3Hash,
}

impl TryFrom<ComponentRevisionIdentityRecord> for DeploymentPlanComponentEntry {
    type Error = DeployRepoError;
    fn try_from(value: ComponentRevisionIdentityRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: ComponentId(value.component_id),
            revision: value.revision_id.try_into()?,
            name: ComponentName(value.name),
            hash: value.hash.into(),
        })
    }
}

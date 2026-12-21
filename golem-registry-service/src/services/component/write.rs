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

use super::{ComponentError, component_check, environment_from_component_record};
use crate::metrics::storage::record_component_uploaded;
use crate::repo::component::ComponentRepo;
use crate::repo::model::card::CardRecord;
use crate::repo::model::component::{ComponentRepoError, ComponentRevisionRecord};
use crate::services::account_usage::AccountUsageService;
use crate::services::card::prepare_initial_card_for_minting;
use crate::services::component::utils::{ComponentFilesArchiveReader, map_archive_stream_error};
use crate::services::component_compilation::ComponentCompilationService;
use crate::services::component_object_store::ComponentObjectStore;
use crate::services::decision::{Decisions, component_target, hide_refusal};
use crate::services::deployment::environment_check;
use crate::services::environment::EnvironmentError;
use crate::services::environment::EnvironmentService;
use crate::services::environment::environment_view_check;
use crate::services::environment_plugin_grant::{
    EnvironmentPluginGrantError, EnvironmentPluginGrantService,
};
use crate::services::registry_change_notifier::{
    RegistryChangeNotifier, RequiresNotificationSignalExt,
};
use crate::services::run_cpu_bound_work;
use anyhow::Context;
use golem_common::base_model::component_metadata::{
    AgentTypeProvisionConfig, ComponentProvisionConfig, ConfigBinding, ConfigBindingOrigin,
    ConfigBindingSource, ConfigBindings,
};
use golem_common::base_model::environment_plugin_grant::EnvironmentPluginGrantWithDetails;
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentConfigSource;
use golem_common::model::agent::TypedAgentConfigEntry;
use golem_common::model::agent::{AgentFileContentHash, AgentTypeName, InitialAgentFileUpload};
use golem_common::model::authority::{CatalogOperation, Operation, Resource};
use golem_common::model::card::{
    CardManagedBy, CardManagedByAgentInitial, CardManagedByComponentInitial,
    ComponentResourcePattern, ComponentVerb, DelegationSurface, EnvironmentVerb, PolymorphicCard,
};
use golem_common::model::component::{
    AgentFilePath, ArchiveFilePath, ComponentCreation, ComponentId, ComponentName,
    ComponentPackageMetadata, ComponentRevision, ComponentUpdate, ConfigBindingDto,
    InitialAgentFile, InstalledPlugin, PluginComponentSource, PluginGrantSource,
    PluginInstallation, PluginInstallationAction, PluginInstallationId, PluginInstallationSource,
    ToolDeploymentConfigCreation, ToolDeploymentConfigUpdate, ToolProvisionConfigCreation,
    ToolProvisionConfigUpdate,
};
use golem_common::model::component::{
    AgentTypeProvisionConfigCreation, AgentTypeProvisionConfigUpdate,
};
use golem_common::model::component_metadata::{ComponentMetadata, OplogProcessorConfigDeclaration};
use golem_common::model::environment::{Environment, EnvironmentId};
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId;
use golem_common::model::tool::{
    ToolDeclarationConfig, ToolDeploymentMetadata, ToolName, ToolProvisionConfig,
};
use golem_common::model::tool_middleware::{ToolMiddlewareDeploymentMetadata, ToolMiddlewareName};
use golem_common::schema::SchemaValue;
use golem_common::schema::agent::{AgentTypeSchema, typed_schema_value_with_projected_defs};
use golem_common::schema::config::{ConfigOrigin, ConfigSchema};
use golem_common::schema::tool::Tool;
use golem_common::schema::tool::ToolMiddleware;
use golem_common::schema::tool::validation::{validate_tool, validate_tool_middleware};
use golem_common::schema::validation::{is_equivalent_cross_graph, validate_value};
use golem_component_analysis::ComponentProcessingError;
use golem_schema::schema::render::from_untrusted_json_value;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::component::Component;
use golem_service_base::replayable_stream::{ContentHash, ReplayableStream};
use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
use itertools::Itertools;
use std::collections::HashSet;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Instant;
use tempfile::NamedTempFile;
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tracing::{debug, info};

#[derive(Clone)]
struct ComponentFileUploadLimiter {
    semaphore: Arc<Semaphore>,
    max_concurrent_files: NonZeroUsize,
}

impl ComponentFileUploadLimiter {
    fn new(max_concurrent_files: NonZeroUsize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent_files.get())),
            max_concurrent_files,
        }
    }

    async fn acquire(&self) -> Result<OwnedSemaphorePermit, AcquireError> {
        self.semaphore.clone().acquire_owned().await
    }
}

pub struct ComponentWriteService {
    component_repo: Arc<dyn ComponentRepo>,
    object_store: Arc<ComponentObjectStore>,
    component_compilation: Arc<dyn ComponentCompilationService>,
    initial_agent_files_service: Arc<InitialAgentFilesService>,
    account_usage_service: Arc<AccountUsageService>,
    environment_service: Arc<EnvironmentService>,
    environment_plugin_grant_service: Arc<EnvironmentPluginGrantService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    component_file_upload_limiter: ComponentFileUploadLimiter,
    max_uncompressed_file_size: u64,
    max_uncompressed_archive_size: u64,
    decisions: Decisions,
}

impl ComponentWriteService {
    pub fn new(
        component_repo: Arc<dyn ComponentRepo>,
        object_store: Arc<ComponentObjectStore>,
        component_compilation: Arc<dyn ComponentCompilationService>,
        initial_agent_files_service: Arc<InitialAgentFilesService>,
        account_usage_service: Arc<AccountUsageService>,
        environment_service: Arc<EnvironmentService>,
        environment_plugin_grant_service: Arc<EnvironmentPluginGrantService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        max_concurrent_component_files: NonZeroUsize,
        max_uncompressed_file_size: u64,
        max_uncompressed_archive_size: u64,
        decisions: Decisions,
    ) -> Self {
        Self {
            component_repo,
            object_store,
            component_compilation,
            initial_agent_files_service,
            account_usage_service,
            environment_service,
            environment_plugin_grant_service,
            registry_change_notifier,
            component_file_upload_limiter: ComponentFileUploadLimiter::new(
                max_concurrent_component_files,
            ),
            max_uncompressed_file_size,
            max_uncompressed_archive_size,
            decisions,
        }
    }

    /// The environment `environment_id`, without an access check, as the parent of a component
    /// write: a missing environment is "parent environment not found".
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

    /// Decides `operation` on the existing component `component_name` of `environment`: today's
    /// view check of the component, whose refusal is "component not found", then today's check
    /// of `verb`, whose refusal keeps its error.
    async fn decide_on_component(
        &self,
        auth: &AuthCtx,
        operation: CatalogOperation,
        environment: &Environment,
        component_name: &ComponentName,
        verb: ComponentVerb,
        not_found: impl FnOnce() -> ComponentError,
    ) -> Result<(), ComponentError> {
        let view = component_check(
            environment,
            component_name,
            ComponentVerb::View,
            ComponentResourcePattern::Any,
        );
        self.decisions
            .decide_checks(
                auth,
                Operation::single(
                    operation,
                    Resource::None,
                    component_target(environment, component_name),
                ),
                vec![
                    view.clone(),
                    component_check(
                        environment,
                        component_name,
                        verb,
                        ComponentResourcePattern::Any,
                    ),
                ],
            )
            .await
            .map_err(|error| hide_refusal(error, &view, not_found))?;
        Ok(())
    }

    pub async fn upload_initial_agent_file(
        &self,
        environment_id: EnvironmentId,
        data: Arc<NamedTempFile>,
        auth: &AuthCtx,
    ) -> Result<InitialAgentFileUpload, ComponentError> {
        let environment = self.parent_environment(environment_id).await?;

        let size = data.length().await?;
        let stream = data.map_item(|item| item.map(|bytes| bytes.to_vec()));
        store_initial_agent_file_stream(
            self.initial_agent_files_service.as_ref(),
            &self.decisions,
            &environment,
            stream,
            size,
            auth,
        )
        .await
    }

    fn prepare_initial_permission_card_record(
        &self,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        agent_type_name: &AgentTypeName,
        initial_permissions: &golem_common::model::component::AgentTypeInitialPermissions,
        auth: &AuthCtx,
    ) -> Result<(PolymorphicCard, CardRecord), ComponentError> {
        let delegation_surface =
            auth.delegation_surface_for_card_derivation("create agent initial permission card")?;
        let card = prepare_agent_initial_card_for_minting(
            agent_type_name,
            initial_permissions,
            delegation_surface,
        )?;
        let record = CardRecord::polymorphic_creation(
            card,
            Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                component_id,
                component_revision,
                agent_type: agent_type_name.clone(),
            })),
        );
        let card = record.clone().try_into()?;

        Ok((card, record))
    }

    fn prepare_component_initial_permission_card_record(
        &self,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        initial_permissions: &golem_common::model::component::AgentTypeInitialPermissions,
        auth: &AuthCtx,
    ) -> Result<(PolymorphicCard, CardRecord), ComponentError> {
        let delegation_surface = auth
            .delegation_surface_for_card_derivation("create component initial permission card")?;
        let card = prepare_initial_card_for_minting(initial_permissions, delegation_surface)
            .map_err(|message| ComponentError::InvalidComponentInitialPermissionCard { message })?;
        let record = CardRecord::polymorphic_creation(
            card,
            Some(CardManagedBy::ComponentInitial(
                CardManagedByComponentInitial {
                    component_id,
                    component_revision,
                },
            )),
        );
        let card = record.clone().try_into()?;
        Ok((card, record))
    }

    pub async fn create(
        &self,
        environment_id: EnvironmentId,
        component_creation: ComponentCreation,
        wasm: Vec<u8>,
        files_archive: Option<NamedTempFile>,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        info!(environment_id = %environment_id, "Create component");

        let wasm: Arc<[u8]> = Arc::from(wasm);

        let environment = self.parent_environment(environment_id).await?;
        decide_component_creation(
            &self.decisions,
            auth,
            &environment,
            &component_creation.component_name,
        )
        .await?;

        validate_package_metadata(
            &component_creation.component_name,
            component_creation.package_metadata.as_ref(),
            Some(&wasm),
        )?;

        // Fast path check to avoid processing the component if we are going to reject it anyway
        self.component_repo
            .get_staged_by_name(environment_id.0, &component_creation.component_name.0)
            .await?
            .map_or(Ok(()), |_| {
                Err(ComponentError::ComponentWithNameAlreadyExists(
                    component_creation.component_name.clone(),
                ))
            })?;

        self.account_usage_service
            .ensure_new_component_within_limits(
                environment.owner_account_id,
                u64::try_from(wasm.len()).unwrap(),
            )
            .await?;

        let referenced_paths: HashSet<ArchiveFilePath> = component_creation
            .component_provision_config
            .files
            .keys()
            .cloned()
            .chain(
                component_creation
                    .agent_type_provision_configs
                    .values()
                    .flat_map(|c| c.files.keys().cloned())
                    .chain(
                        component_creation
                            .tool_deployment_configs
                            .values()
                            .flat_map(|config| config.provision.files.keys().cloned()),
                    ),
            )
            .chain(
                component_creation
                    .tool_middleware_provision_configs
                    .values()
                    .flat_map(|config| config.files.keys().cloned()),
            )
            .collect();
        let uploaded_files = match files_archive {
            Some(archive) => {
                self.upload_agent_files(environment_id, archive, &referenced_paths)
                    .await?
            }
            None => HashMap::new(),
        };

        let component_id = ComponentId::new();

        // Batch-resolve all plugin sources referenced across all agent types in one pass,
        // so the same grant or processor component is only fetched once even if shared.
        let all_installations: Vec<&PluginInstallation> = component_creation
            .component_provision_config
            .plugin_installations
            .iter()
            .chain(
                component_creation
                    .agent_type_provision_configs
                    .values()
                    .flat_map(|c| c.plugin_installations.iter()),
            )
            .chain(
                component_creation
                    .tool_deployment_configs
                    .values()
                    .flat_map(|config| config.provision.plugin_installations.iter()),
            )
            .chain(
                component_creation
                    .tool_middleware_provision_configs
                    .values()
                    .flat_map(|config| config.plugin_installations.iter()),
            )
            .collect();
        let resolved_grants = self
            .resolve_plugin_sources(&environment, all_installations, auth)
            .await?;

        let mut provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig> =
            BTreeMap::new();
        let mut cards_to_create = Vec::new();

        let component_files = resolve_component_files_for_creation(
            &component_creation.component_provision_config.files,
            &uploaded_files,
        )?;
        let component_plugins = resolve_plugins_for_creation(
            &component_creation
                .component_provision_config
                .plugin_installations,
            &resolved_grants,
            auth.access_account_id(),
        )?;
        let (component_initial_permissions, component_card_record) = self
            .prepare_component_initial_permission_card_record(
                component_id,
                ComponentRevision::INITIAL,
                &component_creation
                    .component_provision_config
                    .initial_permissions,
                auth,
            )?;
        cards_to_create.push(component_card_record);
        let component_provision_config = ComponentProvisionConfig {
            initial_permissions: component_initial_permissions,
            env: component_creation.component_provision_config.env.clone(),
            plugins: component_plugins,
            files: component_files,
        };

        for (agent_type_name, creation) in &component_creation.agent_type_provision_configs {
            let agent_type = component_creation
                .agent_types
                .iter()
                .find(|t| &t.type_name == agent_type_name)
                .ok_or_else(|| {
                    ComponentError::UndeclaredAgentTypeInProvisionConfig(agent_type_name.clone())
                })?;

            let files = resolve_files_for_creation(agent_type_name, creation, &uploaded_files)?;
            let plugins = resolve_plugins_for_creation(
                &creation.plugin_installations,
                &resolved_grants,
                auth.access_account_id(),
            )?;
            let config =
                validate_and_transform_config_entries(agent_type, creation.config.clone())?;
            let (initial_permission, card_record) = self.prepare_initial_permission_card_record(
                component_id,
                ComponentRevision::INITIAL,
                agent_type_name,
                &creation.initial_permissions,
                auth,
            )?;
            cards_to_create.push(card_record);

            provision_configs.insert(
                agent_type_name.clone(),
                AgentTypeProvisionConfig {
                    initial_permissions: initial_permission,
                    env: creation.env.clone(),
                    config,
                    plugins,
                    files,
                },
            );
        }

        let tool_deployment_metadata = resolve_tool_deployment_metadata_for_creation(
            component_creation.tools,
            component_creation.tool_deployment_configs,
            &uploaded_files,
            &resolved_grants,
            auth.access_account_id(),
        )?;
        let tool_middleware_deployment_metadata =
            resolve_tool_middleware_deployment_metadata_for_creation(
                component_creation.tool_middlewares,
                component_creation.tool_middleware_provision_configs,
                &uploaded_files,
                &resolved_grants,
                auth.access_account_id(),
            )?;

        let component_metadata = analyze_and_validate_component_wasm(
            component_provision_config,
            component_creation.agent_types,
            component_creation.oplog_processor_config,
            wasm.clone(),
            provision_configs,
            tool_deployment_metadata,
            tool_middleware_deployment_metadata,
        )
        .await?;
        validate_component_metadata_invariants(&component_metadata)?;

        let component_size = wasm.len() as u64;
        let (wasm_hash, upload) = self
            .object_store
            .stage(
                self.component_repo.as_ref(),
                environment.owner_account_id,
                wasm,
            )
            .await?;
        record_component_uploaded(component_size);

        let record = ComponentRevisionRecord::creation(
            component_id,
            component_size,
            component_metadata,
            wasm_hash,
            component_creation.package_metadata,
            upload.object_key.clone(),
            auth.actor_account_id(),
        );

        let result = self
            .component_repo
            .create_with_upload(
                environment_id.0,
                &component_creation.component_name.0,
                record,
                cards_to_create,
                Some(upload.clone()),
            )
            .await;
        if result.is_err() {
            self.object_store
                .abandon_upload(self.component_repo.as_ref(), &upload.object_key)
                .await;
        }
        let stored_component: Component = result
            .map_err(|err| match err {
                ComponentRepoError::ConcurrentModification
                | ComponentRepoError::VersionAlreadyExists { .. } => {
                    ComponentError::ConcurrentUpdate
                }
                ComponentRepoError::ComponentViolatesUniqueness => {
                    ComponentError::ComponentWithNameAlreadyExists(
                        component_creation.component_name,
                    )
                }
                other => other.into(),
            })?
            .try_into_model(
                environment.application_id,
                environment.owner_account_id,
                environment.owner_account_email.clone(),
                environment.application_name.clone(),
                environment.name.clone(),
            )?;

        self.component_compilation
            .enqueue_compilation(
                environment_id,
                component_id,
                stored_component.revision,
                stored_component.wasm_hash,
            )
            .await;

        Ok(stored_component)
    }

    pub async fn update(
        &self,
        component_id: ComponentId,
        component_update: ComponentUpdate,
        new_wasm: Option<Vec<u8>>,
        new_files_archive: Option<NamedTempFile>,
        auth: &AuthCtx,
    ) -> Result<Component, ComponentError> {
        let new_wasm: Option<Arc<[u8]>> = new_wasm.map(Arc::from);

        let component_record = self
            .component_repo
            .get_staged_by_id(component_id.0)
            .await?
            .ok_or(ComponentError::ComponentNotFound(component_id))?;

        let environment = environment_from_component_record(&component_record)?;

        let component_name = ComponentName(component_record.component.name.clone());

        self.decide_on_component(
            auth,
            CatalogOperation::UpdateComponent,
            &environment,
            &component_name,
            ComponentVerb::Update,
            || ComponentError::ComponentNotFound(component_id),
        )
        .await?;

        let ComponentUpdate {
            current_revision,
            package_metadata,
            component_provision_config,
            agent_types: agent_type_update,
            oplog_processor_config,
            agent_type_provision_config_updates,
            tools: tool_update,
            tool_deployment_config_updates,
            tool_middlewares: tool_middleware_update,
            tool_middleware_provision_config_updates,
            allow_incompatible_config,
        } = component_update;

        if allow_incompatible_config && environment.compatibility_check {
            return Err(ComponentError::ResetOverrideRequiresCompatibilityCheckDisabled);
        }

        let mut component = component_record.try_into_model()?;

        if current_revision != component.revision {
            Err(ComponentError::ConcurrentUpdate)?
        };

        validate_package_metadata(
            &component_name,
            package_metadata.as_ref(),
            new_wasm.as_deref(),
        )?;
        if new_wasm.is_none() && oplog_processor_config.is_some() {
            return Err(ComponentError::InvalidComponentConfig(
                "processor config declaration requires a Wasm upload".into(),
            ));
        }

        refuse_self_installation(
            &component_name,
            component_provision_config
                .iter()
                .flat_map(|config| config.plugin_installations.iter())
                .chain(
                    agent_type_provision_config_updates
                        .iter()
                        .flat_map(|updates| updates.values())
                        .flat_map(|update| installs_of(&update.plugin_updates)),
                )
                .chain(
                    tool_deployment_config_updates
                        .iter()
                        .flat_map(|updates| updates.values())
                        .filter_map(|update| update.provision.as_ref())
                        .flat_map(|update| installs_of(&update.plugin_updates)),
                )
                .chain(
                    tool_middleware_provision_config_updates
                        .iter()
                        .flat_map(|updates| updates.values())
                        .flat_map(|update| installs_of(&update.plugin_updates)),
                ),
        )?;

        component.revision = component.revision.next()?;

        let environment_id = component.environment_id;
        let component_id = component.id;

        info!(environment_id = %environment_id, "Update component");

        let agent_types_changed = agent_type_update.is_some();
        let tools_changed = tool_update.is_some();
        let tool_middlewares_changed = tool_middleware_update.is_some();

        // When no agent type update is supplied, fall back to the schema-native
        // agent types already stored on the existing component metadata.
        let agent_types = match agent_type_update {
            Some(agent_types) => agent_types,
            None => component.metadata.agent_types().to_vec(),
        };
        let pending_component_provision_config = component_provision_config;
        let mut final_component_provision_config =
            component.metadata.component_provision_config().clone();

        let (tool_definitions, mut final_tool_deployment_metadata) = tool_state_for_update(
            component.metadata.tools(),
            tool_update,
            tool_deployment_config_updates.as_ref(),
        )?;
        let (tool_middleware_definitions, mut final_tool_middleware_deployment_metadata) =
            tool_middleware_state_for_update(
                component.metadata.tool_middlewares(),
                tool_middleware_update,
            )?;

        let mut final_provision_configs = component.metadata.agent_type_provision_configs().clone();
        let mut cards_to_create = Vec::new();
        if agent_types_changed {
            final_provision_configs =
                provision_configs_for_agent_types(&agent_types, final_provision_configs);
        }

        let referenced_paths: HashSet<ArchiveFilePath> = pending_component_provision_config
            .iter()
            .flat_map(|config| config.files.keys().cloned())
            .chain(
                agent_type_provision_config_updates
                    .iter()
                    .flat_map(|updates| updates.values())
                    .flat_map(|update| update.files_to_add_or_update.keys().cloned())
                    .chain(
                        tool_deployment_config_updates
                            .iter()
                            .flat_map(|updates| updates.values())
                            .filter_map(|update| update.provision.as_ref())
                            .flat_map(|update| update.files_to_add_or_update.keys().cloned()),
                    ),
            )
            .chain(
                tool_middleware_provision_config_updates
                    .iter()
                    .flat_map(|updates| updates.values())
                    .flat_map(|update| update.files_to_add_or_update.keys().cloned()),
            )
            .collect();
        let uploaded_files = match new_files_archive {
            Some(archive) => {
                self.upload_agent_files(environment_id, archive, &referenced_paths)
                    .await?
            }
            None => HashMap::new(),
        };

        if let Some(config) = pending_component_provision_config {
            let grants = self
                .resolve_plugin_sources(&environment, config.plugin_installations.iter(), auth)
                .await?;
            let (initial_permissions, card_record) = self
                .prepare_component_initial_permission_card_record(
                    component_id,
                    component.revision,
                    &config.initial_permissions,
                    auth,
                )?;
            cards_to_create.push(card_record);
            let mut plugins = resolve_plugins_for_creation(
                &config.plugin_installations,
                &grants,
                auth.access_account_id(),
            )?;
            for plugin in &mut plugins {
                if let Some(previous) =
                    final_component_provision_config
                        .plugins
                        .iter()
                        .find(|previous| {
                            previous.installation_name == plugin.installation_name
                                && previous.has_same_source(plugin)
                        })
                {
                    plugin.installation_id = previous.installation_id;
                    plugin.installed_by = previous.installed_by;
                }
            }
            final_component_provision_config = ComponentProvisionConfig {
                initial_permissions,
                env: config.env,
                plugins,
                files: resolve_component_files_for_creation(&config.files, &uploaded_files)?,
            };
        }

        let mut provision_configs_changed = false;

        if let Some(updates) = agent_type_provision_config_updates {
            provision_configs_changed = true;

            for (agent_type_name, update) in updates {
                let agent_type = agent_types
                    .iter()
                    .find(|agent_type| agent_type.type_name == agent_type_name)
                    .ok_or_else(|| {
                        ComponentError::UndeclaredAgentTypeInProvisionConfig(
                            agent_type_name.clone(),
                        )
                    })?;

                let updated = if let Some(existing) =
                    final_provision_configs.get(&agent_type_name).cloned()
                {
                    self.apply_provision_config_update(
                        &agent_type_name,
                        component.id,
                        component.revision,
                        existing,
                        update,
                        &uploaded_files,
                        agent_type,
                        &environment,
                        auth,
                        &mut cards_to_create,
                    )
                    .await?
                } else {
                    self.create_provision_config_from_update(
                        &agent_type_name,
                        component.id,
                        component.revision,
                        update,
                        &uploaded_files,
                        agent_type,
                        &environment,
                        auth,
                        &mut cards_to_create,
                    )
                    .await?
                };

                final_provision_configs.insert(agent_type_name, updated);
            }
        }

        let mut tool_deployment_configs_changed = false;
        if let Some(updates) = tool_deployment_config_updates {
            tool_deployment_configs_changed = true;
            for (tool_name, update) in updates {
                let existing = final_tool_deployment_metadata
                    .remove(&tool_name)
                    .or_else(|| component.metadata.tools().get(&tool_name).cloned());
                let definition = selected_tool_definition_for_update(
                    &tool_name,
                    &tool_definitions,
                    existing.as_ref(),
                    &update,
                )?;
                let updated = self
                    .apply_tool_deployment_config_update(
                        &tool_name,
                        definition,
                        existing,
                        update,
                        &uploaded_files,
                        &environment,
                        auth,
                    )
                    .await?;
                final_tool_deployment_metadata.insert(tool_name, updated);
            }
        }

        let mut tool_middleware_provision_configs_changed = false;
        if let Some(updates) = tool_middleware_provision_config_updates {
            tool_middleware_provision_configs_changed = true;
            for (name, update) in updates {
                let definition = tool_middleware_definitions.get(&name).ok_or_else(|| {
                    ComponentError::UndeclaredToolMiddlewareInProvisionConfig(name.clone())
                })?;
                let existing = final_tool_middleware_deployment_metadata.remove(&name);
                let tool_name = ToolName::try_from(name.as_str()).expect("same identifier syntax");
                let provision = self
                    .apply_tool_provision_config_update(
                        &tool_name,
                        existing.map(|metadata| metadata.provision),
                        update,
                        &uploaded_files,
                        &environment,
                        auth,
                    )
                    .await?;
                final_tool_middleware_deployment_metadata.insert(
                    name,
                    ToolMiddlewareDeploymentMetadata {
                        definition: definition.clone(),
                        provision,
                    },
                );
            }
        }
        for name in tool_middleware_definitions.keys() {
            if !final_tool_middleware_deployment_metadata.contains_key(name) {
                return Err(ComponentError::MissingToolMiddlewareProvisionConfig(
                    name.clone(),
                ));
            }
        }

        if agent_types_changed && !allow_incompatible_config {
            for (agent_type_name, config) in &final_provision_configs {
                let agent_type = agent_types
                    .iter()
                    .find(|agent_type| &agent_type.type_name == agent_type_name)
                    .ok_or_else(|| {
                        ComponentError::UndeclaredAgentTypeInProvisionConfig(
                            agent_type_name.clone(),
                        )
                    })?;
                check_config_entries_match(agent_type, &config.config)?;
            }
        }

        if let Some(new_wasm) = &new_wasm {
            self.account_usage_service
                .ensure_updated_component_within_limits(
                    environment.owner_account_id,
                    u64::try_from(new_wasm.len()).unwrap(),
                    component.component_size,
                )
                .await?;

            component.package_metadata = package_metadata;
            let metadata = analyze_and_validate_component_wasm(
                final_component_provision_config.clone(),
                agent_types,
                oplog_processor_config,
                new_wasm.clone(),
                final_provision_configs,
                final_tool_deployment_metadata,
                final_tool_middleware_deployment_metadata,
            )
            .await?;
            component.metadata = metadata;
        } else if agent_types_changed || tools_changed || tool_middlewares_changed {
            // TODO: skip the download here
            let old_data = self
                .object_store
                .get(environment.owner_account_id, &component.object_store_key)
                .await?;

            let metadata = analyze_and_validate_component_wasm(
                final_component_provision_config.clone(),
                agent_types,
                component.metadata.oplog_processor_config().cloned(),
                Arc::from(old_data),
                final_provision_configs,
                final_tool_deployment_metadata,
                final_tool_middleware_deployment_metadata,
            )
            .await?;
            component.metadata = metadata;
        } else {
            component.metadata = component
                .metadata
                .with_component_provision_config(final_component_provision_config);
            if provision_configs_changed {
                component.metadata = component
                    .metadata
                    .with_provision_configs(final_provision_configs);
            }
            if tool_deployment_configs_changed {
                component.metadata = component
                    .metadata
                    .with_tools(final_tool_deployment_metadata);
            }
            if tool_middleware_provision_configs_changed {
                component.metadata = component
                    .metadata
                    .with_tool_middlewares(final_tool_middleware_deployment_metadata);
            }
        }

        validate_component_metadata_invariants(&component.metadata)?;
        let upload = if let Some(new_wasm) = new_wasm {
            let new_wasm_bytes = new_wasm.len() as u64;
            let (wasm_hash, staged) = self
                .object_store
                .stage(
                    self.component_repo.as_ref(),
                    environment.owner_account_id,
                    new_wasm,
                )
                .await?;
            component.wasm_hash = wasm_hash;
            component.object_store_key.clone_from(&staged.object_key);
            record_component_uploaded(new_wasm_bytes);
            Some(staged)
        } else {
            None
        };

        let record = ComponentRevisionRecord::from_model(component, auth.actor_account_id());

        let result = self
            .component_repo
            .update_with_upload(record, cards_to_create, upload.clone())
            .await;
        if let Some(upload) = upload.filter(|_| result.is_err()) {
            self.object_store
                .abandon_upload(self.component_repo.as_ref(), &upload.object_key)
                .await;
        }
        let stored_component: Component = result
            .map_err(|err| match err {
                ComponentRepoError::ConcurrentModification => ComponentError::ConcurrentUpdate,
                ComponentRepoError::VersionAlreadyExists { version } => {
                    ComponentError::ComponentVersionAlreadyExists(version)
                }
                other => other.into(),
            })?
            .try_into_model(
                environment.application_id,
                environment.owner_account_id,
                environment.owner_account_email.clone(),
                environment.application_name.clone(),
                environment.name.clone(),
            )?;

        self.component_compilation
            .enqueue_compilation(
                environment_id,
                component_id,
                stored_component.revision,
                stored_component.wasm_hash,
            )
            .await;

        Ok(stored_component)
    }

    pub async fn delete(
        &self,
        component_id: ComponentId,
        current_revision: ComponentRevision,
        auth: &AuthCtx,
    ) -> Result<(), ComponentError> {
        let component_record = self
            .component_repo
            .get_staged_by_id(component_id.0)
            .await?
            .ok_or(ComponentError::ComponentNotFound(component_id))?;

        let environment = environment_from_component_record(&component_record)?;

        let component_name = ComponentName(component_record.component.name.clone());
        self.decide_on_component(
            auth,
            CatalogOperation::DeleteComponent,
            &environment,
            &component_name,
            ComponentVerb::Delete,
            || ComponentError::ComponentNotFound(component_id),
        )
        .await?;

        let component = component_record.try_into_model()?;

        if current_revision != component.revision {
            Err(ComponentError::ConcurrentUpdate)?
        };

        self.component_repo
            .delete(
                auth.actor_account_id().0,
                component_id.0,
                current_revision.next()?.into(),
            )
            .await
            .map_err(|err| match err {
                ComponentRepoError::ConcurrentModification => ComponentError::ConcurrentUpdate,
                ComponentRepoError::ComponentSourceInUse => {
                    ComponentError::ComponentSourceInUse(component_id)
                }
                other => other.into(),
            })?
            .signal_new_events_available(self.registry_change_notifier.as_ref());

        Ok(())
    }

    async fn upload_agent_files(
        &self,
        environment_id: EnvironmentId,
        archive: NamedTempFile,
        referenced_paths: &HashSet<ArchiveFilePath>,
    ) -> Result<HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>, ComponentError> {
        let started = Instant::now();
        let archive = ComponentFilesArchiveReader::open(archive).await?;
        let mut tasks = JoinSet::new();
        let mut uploaded = HashMap::new();
        let referenced_entries = archive.referenced_entries(
            referenced_paths,
            self.max_uncompressed_file_size,
            self.max_uncompressed_archive_size,
        )?;

        for entry in referenced_entries {
            while let Some(result) = tasks.try_join_next() {
                let (path, file) = result.map_err(anyhow::Error::from)??;
                uploaded.insert(path, file);
            }

            let permit = self
                .component_file_upload_limiter
                .acquire()
                .await
                .map_err(anyhow::Error::from)?;
            let path = entry.path.clone();
            let size = entry.declared_size;
            let stream = archive.stream(entry, self.max_uncompressed_file_size);
            let initial_agent_files_service = self.initial_agent_files_service.clone();

            debug!(path = %path, size, "Uploading component file");
            tasks.spawn(async move {
                let _permit = permit;
                let hash = AgentFileContentHash(
                    stream
                        .content_hash()
                        .await
                        .map_err(map_archive_stream_error)?,
                );
                let key = initial_agent_files_service
                    .put_if_not_exists_with_hash(environment_id, hash, stream)
                    .await
                    .context("Failed to upload component files")
                    .map_err(map_archive_stream_error)?;

                Ok::<_, ComponentError>((path, (key, size)))
            });
        }

        while let Some(result) = tasks.join_next().await {
            let (path, file) = result.map_err(anyhow::Error::from)??;
            uploaded.insert(path, file);
        }

        let uploaded_bytes = uploaded.values().map(|(_, size)| size).sum::<u64>();
        info!(
            file_count = uploaded.len(),
            uploaded_bytes,
            max_concurrent_files = self
                .component_file_upload_limiter
                .max_concurrent_files
                .get(),
            elapsed_ms = started.elapsed().as_millis(),
            "Uploaded component files"
        );

        Ok(uploaded)
    }

    /// Resolves the grants of all installations in a single DB query, and the processor
    /// components that installations name. A processor component is pinned at the revision that
    /// the environment has staged, so the component must be staged before its installations.
    async fn resolve_plugin_sources(
        &self,
        environment: &Environment,
        installations: impl IntoIterator<Item = &PluginInstallation>,
        auth: &AuthCtx,
    ) -> Result<ResolvedPluginSources, ComponentError> {
        let mut grant_ids = HashSet::new();
        let mut component_names = HashSet::new();
        for installation in installations {
            match &installation.source {
                PluginInstallationSource::Grant(source) => {
                    grant_ids.insert(source.environment_plugin_grant_id);
                }
                PluginInstallationSource::Component(source) => {
                    component_names.insert(source.component_name.clone());
                }
            }
        }

        let grants = self
            .environment_plugin_grant_service
            .get_active_by_ids_for_environment(grant_ids, environment, auth)
            .await
            .map_err(|err| match err {
                EnvironmentPluginGrantError::EnvironmentPluginGrantNotFound(id) => {
                    ComponentError::EnvironmentPluginNotFound(id)
                }
                EnvironmentPluginGrantError::Unauthorized(error) => {
                    ComponentError::Unauthorized(error)
                }
                other => other.into(),
            })?;

        let mut processors = HashMap::new();
        for component_name in component_names {
            // The read of an oplog processor is part of the component's create or update, which
            // writes its own record: today's view check, without a record. A processor that the
            // caller may not view is "not found".
            auth.authorize_permission(&component_check(
                environment,
                &component_name,
                ComponentVerb::View,
                ComponentResourcePattern::Any,
            ))
            .map_err(|_| ComponentError::ComponentByNameNotFound(component_name.clone()))?;
            let record = self
                .component_repo
                .get_staged_by_name(environment.id.0, &component_name.0)
                .await?
                .ok_or_else(|| ComponentError::ComponentByNameNotFound(component_name.clone()))?;
            let component: Component = record.try_into_model(
                environment.application_id,
                environment.owner_account_id,
                environment.owner_account_email.clone(),
                environment.application_name.clone(),
                environment.name.clone(),
            )?;
            if !component.metadata.has_oplog_processor() {
                return Err(ComponentError::InvalidOplogProcessorPlugin);
            }
            processors.insert(component_name, component);
        }

        let mut granted_processors = HashMap::new();
        for grant in grants.values() {
            if let (Some(id), Some(revision)) = (
                grant.plugin.oplog_processor_component_id(),
                grant.plugin.oplog_processor_component_revision(),
            ) {
                let component = self.installed_processor_revision(id, revision).await?;
                granted_processors.insert(grant.id, component);
            }
        }
        Ok(ResolvedPluginSources {
            grants,
            processors,
            granted_processors,
        })
    }

    pub(crate) async fn validate_remote_processor_installations(
        &self,
        environment: &Environment,
        plugins: &[InstalledPlugin],
        previous: &[InstalledPlugin],
        auth: &AuthCtx,
    ) -> Result<(), ComponentError> {
        let mut new = Vec::new();
        for plugin in plugins {
            if let Some(prior) = previous
                .iter()
                .find(|prior| prior.installation_id == plugin.installation_id)
            {
                validate_processor_pin(plugin, prior)?;
                if plugin.parameters != prior.parameters {
                    let (Some(id), Some(revision)) = (
                        prior.oplog_processor_component_id,
                        prior.oplog_processor_component_revision,
                    ) else {
                        return Err(ComponentError::InvalidOplogProcessorPlugin);
                    };
                    let component = self.installed_processor_revision(id, revision).await?;
                    validate_processor_installation(
                        &component,
                        &plugin.installation_name,
                        &plugin.parameters,
                    )?;
                }
            } else {
                let environment_plugin_grant_id = plugin
                    .environment_plugin_grant_id
                    .ok_or(ComponentError::InvalidOplogProcessorPlugin)?;
                new.push((
                    plugin,
                    PluginInstallation {
                        installation_name: plugin.installation_name.clone(),
                        source: PluginInstallationSource::Grant(PluginGrantSource {
                            environment_plugin_grant_id,
                        }),
                        priority: plugin.priority,
                        parameters: plugin.parameters.clone(),
                    },
                ));
            }
        }
        let sources = self
            .resolve_plugin_sources(
                environment,
                new.iter().map(|(_, installation)| installation),
                auth,
            )
            .await?;
        for (plugin, installation) in new {
            let resolved = sources.installed_plugin(&installation, auth.access_account_id())?;
            validate_processor_pin(plugin, &resolved)?;
        }
        Ok(())
    }

    async fn installed_processor_revision(
        &self,
        id: ComponentId,
        revision: ComponentRevision,
    ) -> Result<Component, ComponentError> {
        let record = self
            .component_repo
            .get_by_id_and_revision(id.0, revision.into())
            .await?
            .ok_or(ComponentError::ComponentNotFound(id))?;
        Ok(record.record.try_into_model()?)
    }

    async fn update_plugin_installations(
        &self,
        environment: &Environment,
        previous: Vec<InstalledPlugin>,
        updates: Vec<PluginInstallationAction>,
        auth: &AuthCtx,
    ) -> Result<Vec<InstalledPlugin>, ComponentError> {
        let mut updated = previous;

        for update in updates {
            match update {
                PluginInstallationAction::Uninstall(inner) => {
                    let plugin_index = updated
                        .iter()
                        .position(|p| p.installation_name == inner.installation_name)
                        .ok_or(ComponentError::PluginInstallationNotFound(
                            inner.installation_name,
                        ))?;

                    updated.remove(plugin_index);
                }
                PluginInstallationAction::Update(inner) => {
                    let plugin_index = updated
                        .iter()
                        .position(|p| p.installation_name == inner.installation_name)
                        .ok_or(ComponentError::PluginInstallationNotFound(
                            inner.installation_name,
                        ))?;

                    // Currently it's ok to update a plugin even if it was removed from the enviroment / deleted.
                    // Fetch the environment_grant_here if you want to restrict that.

                    let plugin = updated.get_mut(plugin_index).unwrap();
                    let config_changed = inner.new_parameters.is_some();

                    if let Some(new_priority) = inner.new_priority {
                        plugin.priority = new_priority;
                    };

                    if let Some(new_parameters) = inner.new_parameters {
                        plugin.parameters = new_parameters;
                    };

                    if inner.refresh_component {
                        let component_name = ComponentName(plugin.plugin_name.clone());
                        if plugin.environment_plugin_grant_id.is_some() {
                            return Err(ComponentError::InvalidComponentConfig(format!(
                                "Plugin installation {} installs a granted plugin, not a processor component",
                                plugin.installation_name
                            )));
                        }
                        let installation = PluginInstallation {
                            installation_name: plugin.installation_name.clone(),
                            source: PluginInstallationSource::Component(PluginComponentSource {
                                component_name,
                            }),
                            priority: plugin.priority,
                            parameters: plugin.parameters.clone(),
                        };
                        let sources = self
                            .resolve_plugin_sources(
                                environment,
                                std::iter::once(&installation),
                                auth,
                            )
                            .await?;
                        // A new revision of the processor is a new installation: its ID names
                        // the processor worker, which runs one revision. The current
                        // installation stays when the staged revision is the one that it names.
                        let refreshed =
                            sources.installed_plugin(&installation, auth.access_account_id())?;
                        if !refreshed.has_same_source(plugin) {
                            *plugin = refreshed;
                        }
                    } else if config_changed
                        && let (Some(id), Some(revision)) = (
                            plugin.oplog_processor_component_id,
                            plugin.oplog_processor_component_revision,
                        )
                    {
                        let component = self.installed_processor_revision(id, revision).await?;
                        validate_processor_installation(
                            &component,
                            &plugin.installation_name,
                            &plugin.parameters,
                        )?;
                    }

                    // An update keeps `installed_by`: the account that installed the plugin stays
                    // its installer, whatever account changes the priority or the parameters.
                }
                PluginInstallationAction::Install(inner) => {
                    if inner.installation_name.trim().is_empty() {
                        return Err(ComponentError::InvalidComponentConfig(
                            "Plugin installation name must not be blank".to_string(),
                        ));
                    }
                    if updated
                        .iter()
                        .any(|p| p.installation_name == inner.installation_name)
                    {
                        return Err(ComponentError::ConflictingPluginInstallationName(
                            inner.installation_name,
                        ));
                    };

                    let sources = self
                        .resolve_plugin_sources(environment, std::iter::once(&inner), auth)
                        .await?;
                    updated.push(sources.installed_plugin(&inner, auth.access_account_id())?);
                }
            }
        }

        let non_unique_priorities = updated
            .iter()
            .into_group_map_by(|p| p.priority)
            .into_iter()
            .filter(|(_, plugins)| plugins.len() > 1)
            .collect::<HashMap<_, _>>();
        if let Some((priority, _)) = non_unique_priorities.iter().next() {
            return Err(ComponentError::ConflictingPluginPriority(*priority));
        }

        updated.sort_by_key(|p| p.priority);
        Ok(updated)
    }

    async fn apply_provision_config_update(
        &self,
        agent_type_name: &AgentTypeName,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        existing: AgentTypeProvisionConfig,
        update: AgentTypeProvisionConfigUpdate,
        uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
        agent_type: &AgentTypeSchema,
        environment: &Environment,
        auth: &AuthCtx,
        cards_to_create: &mut Vec<CardRecord>,
    ) -> Result<AgentTypeProvisionConfig, ComponentError> {
        let initial_permission = if let Some(initial_permission_update) = update.initial_permissions
        {
            let (initial_permission, card_record) = self.prepare_initial_permission_card_record(
                component_id,
                component_revision,
                agent_type_name,
                &initial_permission_update,
                auth,
            )?;
            cards_to_create.push(card_record);
            initial_permission
        } else {
            existing.initial_permissions
        };

        // Env
        let env = update.env.unwrap_or(existing.env);

        // Config entries: validate and transform new ones, or keep existing
        let config = if let Some(new_config) = update.config {
            validate_and_transform_config_entries(agent_type, new_config)?
        } else {
            existing.config
        };

        // Files: start from existing, remove removed, add/update new ones
        let removed: HashSet<AgentFilePath> = HashSet::from_iter(update.files_to_remove);
        let mut files: HashMap<AgentFilePath, InitialAgentFile> = existing
            .files
            .into_iter()
            .filter(|f| !removed.contains(&f.path))
            .map(|f| (f.path.clone(), f))
            .collect();

        for (archive_path, options) in &update.files_to_add_or_update {
            let (content_hash, size) = uploaded_files.get(archive_path).ok_or_else(|| {
                ComponentError::AgentFileNotFoundInArchive {
                    agent_type: agent_type_name.clone(),
                    archive_path: archive_path.clone(),
                }
            })?;
            files.insert(
                options.target_path.clone(),
                InitialAgentFile {
                    path: options.target_path.clone(),
                    content_hash: *content_hash,
                    permissions: options.permissions,
                    size: *size,
                },
            );
        }

        for (target_path, permissions) in &update.file_permission_updates {
            if let Some(file) = files.get_mut(target_path) {
                file.permissions = *permissions;
            }
        }

        let files = files.into_values().collect();

        // Plugins
        let plugins = self
            .update_plugin_installations(environment, existing.plugins, update.plugin_updates, auth)
            .await?;

        Ok(AgentTypeProvisionConfig {
            initial_permissions: initial_permission,
            env,
            config,
            plugins,
            files,
        })
    }

    async fn create_provision_config_from_update(
        &self,
        agent_type_name: &AgentTypeName,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        update: AgentTypeProvisionConfigUpdate,
        uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
        agent_type: &AgentTypeSchema,
        environment: &Environment,
        auth: &AuthCtx,
        cards_to_create: &mut Vec<CardRecord>,
    ) -> Result<AgentTypeProvisionConfig, ComponentError> {
        let Some(ref initial_permission_update) = update.initial_permissions else {
            return Err(ComponentError::NewAgentTypeMissingInitialPermissions(
                agent_type_name.clone(),
            ));
        };
        let (initial_permission, card_record) = self.prepare_initial_permission_card_record(
            component_id,
            component_revision,
            agent_type_name,
            initial_permission_update,
            auth,
        )?;
        cards_to_create.push(card_record);

        let files = resolve_files_for_update(agent_type_name, &update, uploaded_files)?;

        let config =
            validate_and_transform_config_entries(agent_type, update.config.unwrap_or_default())?;

        let plugins = self
            .update_plugin_installations(environment, Vec::new(), update.plugin_updates, auth)
            .await?;

        Ok(AgentTypeProvisionConfig {
            initial_permissions: initial_permission,
            env: update.env.unwrap_or_default(),
            config,
            plugins,
            files,
        })
    }

    async fn apply_tool_deployment_config_update(
        &self,
        tool_name: &ToolName,
        definition: Tool,
        existing: Option<ToolDeploymentMetadata>,
        mut update: ToolDeploymentConfigUpdate,
        uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<ToolDeploymentMetadata, ComponentError> {
        let provision = match update.provision.take() {
            Some(update) => {
                self.apply_tool_provision_config_update(
                    tool_name,
                    existing
                        .as_ref()
                        .map(|metadata| metadata.configuration.provision.clone()),
                    update,
                    uploaded_files,
                    environment,
                    auth,
                )
                .await?
            }
            None => existing
                .as_ref()
                .map(|metadata| metadata.configuration.provision.clone())
                .ok_or_else(|| ComponentError::MissingToolDeploymentConfig(tool_name.clone()))?,
        };

        updated_tool_deployment_metadata(tool_name, definition, existing, update, provision)
    }

    async fn apply_tool_provision_config_update(
        &self,
        tool_name: &ToolName,
        existing: Option<ToolProvisionConfig>,
        update: ToolProvisionConfigUpdate,
        uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<ToolProvisionConfig, ComponentError> {
        match existing {
            Some(existing) => {
                let files = resolve_tool_files_for_update(
                    tool_name,
                    existing.files,
                    &update,
                    uploaded_files,
                )?;
                let config = update.config.unwrap_or(existing.config);
                let env = update.env.unwrap_or(existing.env);
                let plugins = self
                    .update_plugin_installations(
                        environment,
                        existing.plugins,
                        update.plugin_updates,
                        auth,
                    )
                    .await?;
                Ok(ToolProvisionConfig {
                    config,
                    env,
                    plugins,
                    files,
                })
            }
            None => {
                let files =
                    resolve_tool_files_for_update(tool_name, Vec::new(), &update, uploaded_files)?;
                let plugins = self
                    .update_plugin_installations(
                        environment,
                        Vec::new(),
                        update.plugin_updates,
                        auth,
                    )
                    .await?;
                Ok(ToolProvisionConfig {
                    config: update.config.unwrap_or_else(|| {
                        golem_common::base_model::json::NormalizedJsonValue::new(serde_json::json!(
                            {}
                        ))
                    }),
                    env: update.env.unwrap_or_default(),
                    plugins,
                    files,
                })
            }
        }
    }
}

fn tool_definitions_by_name(tools: Vec<Tool>) -> Result<BTreeMap<ToolName, Tool>, ComponentError> {
    let mut result = BTreeMap::new();
    for tool in tools {
        let raw_name = tool.name().ok_or(ComponentError::MissingToolName)?;
        let name =
            ToolName::try_from(raw_name).map_err(|message| ComponentError::InvalidToolName {
                name: raw_name.to_string(),
                message,
            })?;
        if let Err(errors) = validate_tool(&tool) {
            return Err(ComponentError::InvalidTool {
                tool: name.to_string(),
                errors: errors.into_iter().map(|error| error.to_string()).collect(),
            });
        }
        if result.insert(name.clone(), tool).is_some() {
            return Err(ComponentError::DuplicateToolName(name));
        }
    }
    Ok(result)
}

type ToolState = (
    BTreeMap<ToolName, Tool>,
    BTreeMap<ToolName, ToolDeploymentMetadata>,
);

fn selected_tool_definition_for_update(
    declaration: &ToolName,
    definitions: &BTreeMap<ToolName, Tool>,
    existing: Option<&ToolDeploymentMetadata>,
    update: &ToolDeploymentConfigUpdate,
) -> Result<Tool, ComponentError> {
    let selected = update
        .tool
        .clone()
        .or_else(|| {
            existing.and_then(|metadata| {
                metadata
                    .definition
                    .name()
                    .and_then(|name| ToolName::try_from(name).ok())
            })
        })
        .ok_or_else(|| {
            ComponentError::InvalidComponentConfig(format!(
                "tool declaration '{declaration}' requires an explicit source tool"
            ))
        })?;
    definitions
        .get(&selected)
        .cloned()
        .ok_or(ComponentError::UndeclaredToolInDeploymentConfig(selected))
}

fn updated_tool_deployment_metadata(
    declaration: &ToolName,
    definition: Tool,
    existing: Option<ToolDeploymentMetadata>,
    update: ToolDeploymentConfigUpdate,
    provision: ToolProvisionConfig,
) -> Result<ToolDeploymentMetadata, ComponentError> {
    let binding = update
        .binding
        .or_else(|| {
            existing
                .as_ref()
                .map(|metadata| metadata.configuration.binding.clone())
        })
        .ok_or_else(|| ComponentError::MissingToolDeploymentConfig(declaration.clone()))?;
    let initial_permissions = update
        .initial_permissions
        .or_else(|| {
            existing
                .as_ref()
                .map(|metadata| metadata.configuration.initial_permissions.clone())
        })
        .ok_or_else(|| ComponentError::MissingToolDeploymentConfig(declaration.clone()))?;
    Ok(ToolDeploymentMetadata {
        definition,
        configuration: ToolDeclarationConfig {
            provision,
            binding,
            initial_permissions,
            tools: existing
                .as_ref()
                .map(|metadata| metadata.configuration.tools.clone())
                .unwrap_or_default(),
        },
        components: update.components.unwrap_or_else(|| {
            existing
                .as_ref()
                .map(|metadata| metadata.components.clone())
                .unwrap_or_default()
        }),
        agents: update.agents.unwrap_or_else(|| {
            existing
                .as_ref()
                .map(|metadata| metadata.agents.clone())
                .unwrap_or_default()
        }),
    })
}

fn tool_state_for_update(
    existing: &BTreeMap<ToolName, ToolDeploymentMetadata>,
    replacement: Option<Vec<Tool>>,
    updates: Option<&BTreeMap<ToolName, ToolDeploymentConfigUpdate>>,
) -> Result<ToolState, ComponentError> {
    let (definitions, mut metadata): ToolState = match replacement {
        None => (
            tool_definitions_by_name(
                existing
                    .values()
                    .map(|metadata| metadata.definition.clone())
                    .unique_by(|definition| definition.name().map(str::to_owned))
                    .collect(),
            )?,
            existing.clone(),
        ),
        Some(tools) => {
            let definitions = tool_definitions_by_name(tools)?;
            let metadata = existing
                .iter()
                .filter_map(|(name, metadata)| {
                    definitions
                        .get(&ToolName::try_from(metadata.definition.name()?).ok()?)
                        .map(|definition| {
                            let mut metadata = metadata.clone();
                            metadata.definition = definition.clone();
                            (name.clone(), metadata)
                        })
                })
                .collect();
            (definitions, metadata)
        }
    };
    // An explicit declaration map selects the declarations to keep. Omission preserves them.
    if let Some(updates) = updates {
        metadata.retain(|name, _| updates.contains_key(name));
    }
    Ok((definitions, metadata))
}

fn tool_middleware_definitions_by_name(
    definitions: Vec<ToolMiddleware>,
) -> Result<BTreeMap<ToolMiddlewareName, ToolMiddleware>, ComponentError> {
    let mut result = BTreeMap::new();
    for definition in definitions {
        let name = ToolMiddlewareName::try_from(definition.name.as_str()).map_err(|message| {
            ComponentError::InvalidToolMiddlewareName {
                name: definition.name.clone(),
                message,
            }
        })?;
        if let Err(errors) = validate_tool_middleware(&definition) {
            return Err(ComponentError::InvalidToolMiddleware {
                middleware: name.to_string(),
                errors: errors.into_iter().map(|error| error.to_string()).collect(),
            });
        }
        if result.insert(name.clone(), definition).is_some() {
            return Err(ComponentError::DuplicateToolMiddlewareName(name));
        }
    }
    Ok(result)
}

type ToolMiddlewareState = (
    BTreeMap<ToolMiddlewareName, ToolMiddleware>,
    BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>,
);

fn tool_middleware_state_for_update(
    existing: &BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>,
    replacement: Option<Vec<ToolMiddleware>>,
) -> Result<ToolMiddlewareState, ComponentError> {
    match replacement {
        None => Ok((
            existing
                .iter()
                .map(|(name, metadata)| (name.clone(), metadata.definition.clone()))
                .collect(),
            existing.clone(),
        )),
        Some(definitions) => {
            let definitions = tool_middleware_definitions_by_name(definitions)?;
            let metadata = existing
                .iter()
                .filter_map(|(name, metadata)| {
                    definitions.get(name).map(|definition| {
                        (
                            name.clone(),
                            ToolMiddlewareDeploymentMetadata {
                                definition: definition.clone(),
                                provision: metadata.provision.clone(),
                            },
                        )
                    })
                })
                .collect();
            Ok((definitions, metadata))
        }
    }
}

fn resolve_tool_middleware_deployment_metadata_for_creation(
    definitions: Vec<ToolMiddleware>,
    mut configs: BTreeMap<ToolMiddlewareName, ToolProvisionConfigCreation>,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
    resolved_grants: &ResolvedPluginSources,
    installed_by: AccountId,
) -> Result<BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>, ComponentError> {
    let definitions = tool_middleware_definitions_by_name(definitions)?;
    let mut result = BTreeMap::new();
    for (name, definition) in definitions {
        let config = configs
            .remove(&name)
            .ok_or_else(|| ComponentError::MissingToolMiddlewareProvisionConfig(name.clone()))?;
        let tool_name = ToolName::try_from(name.as_str()).expect("same identifier syntax");
        let provision = resolve_tool_provision_config_for_creation(
            &tool_name,
            config,
            uploaded_files,
            resolved_grants,
            installed_by,
        )?;
        result.insert(
            name,
            ToolMiddlewareDeploymentMetadata {
                definition,
                provision,
            },
        );
    }
    if let Some((name, _)) = configs.into_iter().next() {
        return Err(ComponentError::UndeclaredToolMiddlewareInProvisionConfig(
            name,
        ));
    }
    Ok(result)
}

fn resolve_tool_deployment_metadata_for_creation(
    tools: Vec<Tool>,
    configs: BTreeMap<ToolName, ToolDeploymentConfigCreation>,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
    resolved_grants: &ResolvedPluginSources,
    installed_by: AccountId,
) -> Result<BTreeMap<ToolName, ToolDeploymentMetadata>, ComponentError> {
    let definitions = tool_definitions_by_name(tools)?;
    let mut result = BTreeMap::new();

    for (name, config) in configs {
        let definition = definitions
            .get(&config.tool)
            .ok_or_else(|| ComponentError::UndeclaredToolInDeploymentConfig(config.tool.clone()))?;
        let provision = resolve_tool_provision_config_for_creation(
            &name,
            config.provision,
            uploaded_files,
            resolved_grants,
            installed_by,
        )?;
        result.insert(
            name,
            ToolDeploymentMetadata {
                definition: definition.clone(),
                configuration: ToolDeclarationConfig {
                    provision,
                    binding: config.binding,
                    initial_permissions: config.initial_permissions,
                    tools: Default::default(),
                },
                components: config.components,
                agents: config.agents,
            },
        );
    }

    Ok(result)
}

fn resolve_tool_provision_config_for_creation(
    tool_name: &ToolName,
    creation: ToolProvisionConfigCreation,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
    resolved_grants: &ResolvedPluginSources,
    installed_by: AccountId,
) -> Result<ToolProvisionConfig, ComponentError> {
    Ok(ToolProvisionConfig {
        config: creation.config,
        env: creation.env,
        plugins: resolve_plugins_for_creation(
            &creation.plugin_installations,
            resolved_grants,
            installed_by,
        )?,
        files: resolve_tool_files_for_creation(tool_name, &creation.files, uploaded_files)?,
    })
}

fn resolve_tool_files_for_creation(
    tool_name: &ToolName,
    files: &BTreeMap<ArchiveFilePath, golem_common::model::component::AgentFileOptions>,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
) -> Result<Vec<InitialAgentFile>, ComponentError> {
    let mut result = BTreeMap::new();
    for (archive_path, options) in files {
        let (content_hash, size) = uploaded_files.get(archive_path).ok_or_else(|| {
            ComponentError::ToolFileNotFoundInArchive {
                tool: tool_name.clone(),
                archive_path: archive_path.clone(),
            }
        })?;
        let file = InitialAgentFile {
            path: options.target_path.clone(),
            content_hash: *content_hash,
            permissions: options.permissions,
            size: *size,
        };
        if result.insert(options.target_path.clone(), file).is_some() {
            return Err(ComponentError::ConflictingToolFileTarget {
                tool: tool_name.clone(),
                target_path: options.target_path.to_abs_string(),
            });
        }
    }
    Ok(result.into_values().collect())
}

fn resolve_tool_files_for_update(
    tool_name: &ToolName,
    existing: Vec<InitialAgentFile>,
    update: &ToolProvisionConfigUpdate,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
) -> Result<Vec<InitialAgentFile>, ComponentError> {
    let removed = update
        .files_to_remove
        .iter()
        .collect::<HashSet<&AgentFilePath>>();
    let mut files = existing
        .into_iter()
        .filter(|file| !removed.contains(&file.path))
        .map(|file| (file.path.clone(), file))
        .collect::<BTreeMap<_, _>>();

    let mut updated_targets = HashSet::new();
    for (archive_path, options) in &update.files_to_add_or_update {
        if !updated_targets.insert(options.target_path.clone()) {
            return Err(ComponentError::ConflictingToolFileTarget {
                tool: tool_name.clone(),
                target_path: options.target_path.to_abs_string(),
            });
        }
        let (content_hash, size) = uploaded_files.get(archive_path).ok_or_else(|| {
            ComponentError::ToolFileNotFoundInArchive {
                tool: tool_name.clone(),
                archive_path: archive_path.clone(),
            }
        })?;
        files.insert(
            options.target_path.clone(),
            InitialAgentFile {
                path: options.target_path.clone(),
                content_hash: *content_hash,
                permissions: options.permissions,
                size: *size,
            },
        );
    }

    for (target_path, permissions) in &update.file_permission_updates {
        if let Some(file) = files.get_mut(target_path) {
            file.permissions = *permissions;
        }
    }

    Ok(files.into_values().collect())
}

fn resolve_files_for_update(
    agent_type_name: &AgentTypeName,
    update: &AgentTypeProvisionConfigUpdate,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
) -> Result<Vec<InitialAgentFile>, ComponentError> {
    let mut files = HashMap::new();
    for (archive_path, options) in &update.files_to_add_or_update {
        let (content_hash, size) = uploaded_files.get(archive_path).ok_or_else(|| {
            ComponentError::AgentFileNotFoundInArchive {
                agent_type: agent_type_name.clone(),
                archive_path: archive_path.clone(),
            }
        })?;
        files.insert(
            options.target_path.clone(),
            InitialAgentFile {
                path: options.target_path.clone(),
                content_hash: *content_hash,
                permissions: options.permissions,
                size: *size,
            },
        );
    }

    for (target_path, permissions) in &update.file_permission_updates {
        if let Some(file) = files.get_mut(target_path) {
            file.permissions = *permissions;
        }
    }

    Ok(files.into_values().collect())
}

fn prepare_agent_initial_card_for_minting(
    agent_type_name: &AgentTypeName,
    initial_permissions: &golem_common::model::component::AgentTypeInitialPermissions,
    delegation_surface: &DelegationSurface,
) -> Result<PolymorphicCard, ComponentError> {
    prepare_initial_card_for_minting(initial_permissions, delegation_surface).map_err(|message| {
        ComponentError::InvalidAgentInitialPermissionCard {
            agent_type: agent_type_name.clone(),
            message,
        }
    })
}

fn resolve_files_for_creation(
    agent_type_name: &AgentTypeName,
    creation: &AgentTypeProvisionConfigCreation,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
) -> Result<Vec<InitialAgentFile>, ComponentError> {
    creation
        .files
        .iter()
        .map(|(archive_path, options)| {
            let (content_hash, size) = uploaded_files.get(archive_path).ok_or_else(|| {
                ComponentError::AgentFileNotFoundInArchive {
                    agent_type: agent_type_name.clone(),
                    archive_path: archive_path.clone(),
                }
            })?;
            Ok(InitialAgentFile {
                path: options.target_path.clone(),
                content_hash: *content_hash,
                permissions: options.permissions,
                size: *size,
            })
        })
        .collect()
}

fn resolve_component_files_for_creation(
    files: &BTreeMap<ArchiveFilePath, golem_common::model::component::AgentFileOptions>,
    uploaded_files: &HashMap<ArchiveFilePath, (AgentFileContentHash, u64)>,
) -> Result<Vec<InitialAgentFile>, ComponentError> {
    files
        .iter()
        .map(|(archive_path, options)| {
            let (content_hash, size) = uploaded_files.get(archive_path).ok_or_else(|| {
                ComponentError::InvalidComponentConfig(format!(
                    "file '{archive_path}' was not found in the uploaded archive"
                ))
            })?;
            Ok(InitialAgentFile {
                path: options.target_path.clone(),
                content_hash: *content_hash,
                permissions: options.permissions,
                size: *size,
            })
        })
        .collect()
}

fn config_bindings_with_origins(
    entries: Vec<TypedAgentConfigEntry>,
    mut origins: HashMap<Vec<String>, Vec<ConfigBindingOrigin>>,
) -> ConfigBindings {
    entries
        .into_iter()
        .map(|entry| ConfigBinding {
            origins: origins.remove(&entry.path).unwrap_or_default(),
            ..ConfigBinding::from(entry)
        })
        .collect()
}

fn apply_config_defaults(
    graph: &golem_common::schema::SchemaGraph,
    declarations: &[golem_common::schema::agent::AgentConfigDeclarationSchema],
    owner: &str,
    entries: &mut Vec<TypedAgentConfigEntry>,
) -> Result<(), ComponentError> {
    let schema = ConfigSchema::from_declarations(
        graph,
        declarations,
        &ConfigOrigin {
            file: owner.into(),
            path: vec!["config".into()],
            layer: "code".into(),
            package: None,
        },
    )
    .map_err(|error| ComponentError::InvalidComponentConfig(error.to_string()))?;
    schema.apply_missing_defaults(entries);
    Ok(())
}

fn resolve_plugins_for_creation(
    plugin_installations: &[PluginInstallation],
    sources: &ResolvedPluginSources,
    installed_by: AccountId,
) -> Result<Vec<InstalledPlugin>, ComponentError> {
    let mut result: Vec<InstalledPlugin> = Vec::new();

    for plugin_installation in plugin_installations {
        if plugin_installation.installation_name.trim().is_empty() {
            return Err(ComponentError::InvalidComponentConfig(
                "Plugin installation name must not be blank".to_string(),
            ));
        }
        // ensure the plugin priority is not already used within this agent type
        if result
            .iter()
            .any(|p| p.priority == plugin_installation.priority)
        {
            return Err(ComponentError::ConflictingPluginPriority(
                plugin_installation.priority,
            ));
        };

        if result
            .iter()
            .any(|p| p.installation_name == plugin_installation.installation_name)
        {
            return Err(ComponentError::ConflictingPluginInstallationName(
                plugin_installation.installation_name.clone(),
            ));
        };

        result.push(sources.installed_plugin(plugin_installation, installed_by)?);
    }

    result.sort_by_key(|p| p.priority);
    Ok(result)
}

/// A component revision pins the processor revision that the environment has staged. An update
/// that installs the updated component as its own processor would pin its previous revision.
fn refuse_self_installation<'a>(
    component_name: &ComponentName,
    installations: impl IntoIterator<Item = &'a PluginInstallation>,
) -> Result<(), ComponentError> {
    for installation in installations {
        if matches!(
            &installation.source,
            PluginInstallationSource::Component(source) if &source.component_name == component_name
        ) {
            return Err(ComponentError::InvalidComponentConfig(format!(
                "Plugin installation {} installs component {} as its own oplog processor",
                installation.installation_name, component_name.0
            )));
        }
    }
    Ok(())
}

fn installs_of(updates: &[PluginInstallationAction]) -> impl Iterator<Item = &PluginInstallation> {
    updates.iter().filter_map(|update| match update {
        PluginInstallationAction::Install(installation) => Some(installation),
        _ => None,
    })
}

/// The grants and processor components that a set of plugin installations refers to.
#[derive(Default)]
struct ResolvedPluginSources {
    grants: HashMap<EnvironmentPluginGrantId, EnvironmentPluginGrantWithDetails>,
    processors: HashMap<ComponentName, Component>,
    granted_processors: HashMap<EnvironmentPluginGrantId, Component>,
}

fn validate_processor_pin(
    plugin: &InstalledPlugin,
    expected: &InstalledPlugin,
) -> Result<(), ComponentError> {
    if plugin.environment_plugin_grant_id != expected.environment_plugin_grant_id
        || plugin.plugin_registration_id != expected.plugin_registration_id
        || plugin.plugin_name != expected.plugin_name
        || plugin.plugin_version != expected.plugin_version
        || plugin.oplog_processor_component_id != expected.oplog_processor_component_id
        || plugin.oplog_processor_component_revision != expected.oplog_processor_component_revision
    {
        return Err(ComponentError::InvalidOplogProcessorPlugin);
    }
    Ok(())
}

fn validate_processor_installation(
    component: &Component,
    name: &str,
    parameters: &BTreeMap<String, String>,
) -> Result<(), ComponentError> {
    let declaration = component
        .metadata
        .oplog_processor_config()
        .ok_or(ComponentError::InvalidOplogProcessorPlugin)?;
    declaration
        .fill(parameters, name)
        .map_err(|error| ComponentError::InvalidComponentConfig(error.to_string()))?;
    Ok(())
}

impl ResolvedPluginSources {
    fn installed_plugin(
        &self,
        installation: &PluginInstallation,
        installed_by: AccountId,
    ) -> Result<InstalledPlugin, ComponentError> {
        let installed = InstalledPlugin {
            installation_id: PluginInstallationId::new(),
            installation_name: installation.installation_name.clone(),
            environment_plugin_grant_id: None,
            parameters: installation.parameters.clone(),
            priority: installation.priority,
            plugin_registration_id: None,
            plugin_name: String::new(),
            plugin_version: String::new(),
            oplog_processor_component_id: None,
            oplog_processor_component_revision: None,
            installed_by,
        };
        match &installation.source {
            PluginInstallationSource::Grant(source) => {
                let grant = self.grants.get(&source.environment_plugin_grant_id).ok_or(
                    ComponentError::EnvironmentPluginNotFound(source.environment_plugin_grant_id),
                )?;
                if let Some(component) = self.granted_processors.get(&grant.id) {
                    validate_processor_installation(
                        component,
                        &installation.installation_name,
                        &installation.parameters,
                    )?;
                }
                Ok(InstalledPlugin {
                    environment_plugin_grant_id: Some(grant.id),
                    plugin_registration_id: Some(grant.plugin.id),
                    plugin_name: grant.plugin.name.clone(),
                    plugin_version: grant.plugin.version.clone(),
                    oplog_processor_component_id: grant.plugin.oplog_processor_component_id(),
                    oplog_processor_component_revision: grant
                        .plugin
                        .oplog_processor_component_revision(),
                    ..installed
                })
            }
            PluginInstallationSource::Component(source) => {
                let component = self.processors.get(&source.component_name).ok_or_else(|| {
                    ComponentError::ComponentByNameNotFound(source.component_name.clone())
                })?;
                validate_processor_installation(
                    component,
                    &installation.installation_name,
                    &installation.parameters,
                )?;
                Ok(InstalledPlugin {
                    plugin_name: component.component_name.0.clone(),
                    plugin_version: component.hash.to_string(),
                    oplog_processor_component_id: Some(component.id),
                    oplog_processor_component_revision: Some(component.revision),
                    ..installed
                })
            }
        }
    }
}

fn validate_and_transform_config_entries(
    agent_type: &AgentTypeSchema,
    config_entries: Vec<ConfigBindingDto>,
) -> Result<ConfigBindings, ComponentError> {
    validate_agent_config_declarations(agent_type)?;

    let mut results = Vec::new();
    let mut origins = HashMap::new();
    let mut seen_keys = HashSet::new();

    for config_value in config_entries {
        let matching_declaration = agent_type
            .config
            .iter()
            .find(|c| c.path == config_value.path)
            .ok_or_else(|| ComponentError::AgentConfigNotDeclared {
                agent: agent_type.type_name.clone(),
                key: config_value.path.clone(),
            })?;

        if matching_declaration.source == AgentConfigSource::Secret {
            return Err(
                ComponentError::AgentConfigProvidedSecretWhereOnlyLocalAllowed {
                    agent: agent_type.type_name.clone(),
                    path: config_value.path,
                },
            );
        }

        // The DTO carries the config value as plain user JSON. Decode it
        // (schema-guided) against the agent graph and the declaration's
        // schema-native `value_type` (refs resolve through the agent's `defs`),
        // validate it, then store a self-contained `TypedSchemaValue` whose defs
        // are projected to exactly those reachable from `value_type`.
        let declared_type = &matching_declaration.value_type;

        let schema_value: SchemaValue =
            from_untrusted_json_value(&agent_type.schema, declared_type, &config_value.value.0)
                .map_err(|err| ComponentError::AgentConfigTypeMismatch {
                    agent: agent_type.type_name.clone(),
                    key: config_value.path.clone(),
                    errors: vec![format!("config value is not a valid schema value: {err}")],
                })?;

        validate_value(&agent_type.schema, declared_type, &schema_value).map_err(|errors| {
            ComponentError::AgentConfigTypeMismatch {
                agent: agent_type.type_name.clone(),
                key: config_value.path.clone(),
                errors: errors.iter().map(|e| e.to_string()).collect(),
            }
        })?;

        if !seen_keys.insert(config_value.path.clone()) {
            return Err(ComponentError::AgentConfigDuplicateValue {
                agent: agent_type.type_name.clone(),
                path: config_value.path,
            });
        }

        let value = typed_schema_value_with_projected_defs(
            &agent_type.schema,
            matching_declaration.value_type.clone(),
            schema_value,
        );

        origins.insert(
            config_value.path.clone(),
            config_value.origins.unwrap_or_default(),
        );
        results.push(TypedAgentConfigEntry {
            path: config_value.path,
            value,
        });
    }

    apply_config_defaults(
        &agent_type.schema,
        &agent_type.config,
        &agent_type.type_name.0,
        &mut results,
    )?;
    Ok(config_bindings_with_origins(results, origins))
}

fn check_config_entries_match(
    agent_type: &AgentTypeSchema,
    config: &[ConfigBinding],
) -> Result<(), ComponentError> {
    validate_agent_config_declarations(agent_type)?;

    for entry in config {
        let ConfigBindingSource::Static(value) = &entry.value_source;
        let matching_declaration = agent_type
            .config
            .iter()
            .find(|c| c.path == entry.path)
            .ok_or_else(|| ComponentError::AgentConfigNotDeclared {
                agent: agent_type.type_name.clone(),
                key: entry.path.clone(),
            })?;

        if matching_declaration.source == AgentConfigSource::Secret {
            return Err(
                ComponentError::AgentConfigProvidedSecretWhereOnlyLocalAllowed {
                    agent: agent_type.type_name.clone(),
                    path: entry.path.clone(),
                },
            );
        };

        // Strict compatibility gate. The stored config value is positional
        // (records/variants carry no field/case names at runtime), so it may
        // only be reinterpreted under the updated declaration when the two
        // types are *structurally identical*. Field/case renames, reorderings
        // and width changes are rejected because they would silently change
        // the meaning of the stored value even though it would still
        // "validate" against the new shape. The comparison is cross-graph so
        // the stored value's own graph is compared against the updated agent
        // graph, and coinductive so recursive types terminate.
        // Compare the stored value's own graph against the updated agent graph
        // plus the borrowed declared `value_type`; `is_equivalent_cross_graph`
        // resolves refs through `defs` and never reads `graph.root`, so there is
        // no need to clone the agent's whole `defs` into a temporary graph.
        if !is_equivalent_cross_graph(
            value.graph(),
            value.root_type(),
            &agent_type.schema,
            &matching_declaration.value_type,
        ) {
            return Err(ComponentError::AgentConfigOldConfigNotValid {
                agent: agent_type.type_name.clone(),
                key: entry.path.clone(),
            });
        }
    }
    Ok(())
}

fn validate_package_metadata(
    component: &ComponentName,
    metadata: Option<&ComponentPackageMetadata>,
    wasm: Option<&[u8]>,
) -> Result<(), ComponentError> {
    use sha2::{Digest, Sha256};

    if let Some(metadata) = metadata {
        let wasm =
            wasm.ok_or_else(|| ComponentError::PackageMetadataWithoutWasm(component.clone()))?;
        if format!("sha256:{:x}", Sha256::digest(wasm)) != metadata.layer_digest {
            return Err(ComponentError::PackageLayerDigestMismatch(
                component.clone(),
            ));
        }
    }
    Ok(())
}

async fn analyze_and_validate_component_wasm(
    component_provision_config: ComponentProvisionConfig,
    agent_types: Vec<AgentTypeSchema>,
    oplog_processor_config: Option<OplogProcessorConfigDeclaration>,
    wasm: Arc<[u8]>,
    agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
    tool_deployment_metadata: BTreeMap<ToolName, ToolDeploymentMetadata>,
    tool_middleware_deployment_metadata: BTreeMap<
        ToolMiddlewareName,
        ToolMiddlewareDeploymentMetadata,
    >,
) -> Result<ComponentMetadata, ComponentError> {
    for agent_type in &agent_types {
        agent_type
            .validate()
            .map_err(ComponentProcessingError::Metadata)?;
        validate_agent_config_declarations(agent_type)?;
    }

    run_cpu_bound_work(move || {
        let mut metadata = golem_component_analysis::analyse_component_with_config(
            &wasm,
            component_provision_config,
            agent_types,
            agent_type_provision_configs,
            tool_deployment_metadata,
            tool_middleware_deployment_metadata,
        )?;
        match (metadata.has_oplog_processor(), oplog_processor_config) {
            (true, Some(declaration)) => {
                declaration
                    .validate()
                    .map_err(|error| ComponentError::InvalidComponentConfig(error.to_string()))?;
                metadata.set_oplog_processor_config(declaration);
            }
            (true, None) => {
                return Err(ComponentError::InvalidComponentConfig(
                    "missing processor config declaration".into(),
                ));
            }
            (false, Some(_)) => {
                return Err(ComponentError::InvalidComponentConfig(
                    "processor config declaration requires an oplog processor export".into(),
                ));
            }
            (false, None) => {}
        }
        Ok(metadata)
    })
    .await
}

fn provision_configs_for_agent_types(
    agent_types: &[AgentTypeSchema],
    provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
) -> BTreeMap<AgentTypeName, AgentTypeProvisionConfig> {
    let agent_type_names = agent_types
        .iter()
        .map(|agent_type| &agent_type.type_name)
        .collect::<HashSet<_>>();

    provision_configs
        .into_iter()
        .filter(|(agent_type_name, _)| agent_type_names.contains(agent_type_name))
        .collect()
}

fn validate_component_metadata_invariants(
    metadata: &ComponentMetadata,
) -> Result<(), ComponentError> {
    let mut agent_type_names = HashSet::new();

    for agent_type in metadata.agent_types() {
        if !agent_type_names.insert(agent_type.type_name.clone()) {
            return Err(ComponentError::DuplicateAgentTypeName(
                agent_type.type_name.clone(),
            ));
        }
        if let Some(method) = agent_type
            .methods
            .iter()
            .find(|method| method.name.len() > golem_common::model::MAX_INVOCATION_OPERATION_BYTES)
        {
            return Err(ComponentError::AgentMethodNameTooLong {
                agent_type: agent_type.type_name.clone(),
                method: method.name.clone(),
            });
        }
    }

    for agent_type_name in metadata.agent_type_provision_configs().keys() {
        if !agent_type_names.contains(agent_type_name) {
            return Err(ComponentError::UndeclaredAgentTypeInProvisionConfig(
                agent_type_name.clone(),
            ));
        }
    }

    for agent_type in metadata.agent_types() {
        if !metadata
            .agent_type_provision_configs()
            .contains_key(&agent_type.type_name)
        {
            return Err(ComponentError::MissingAgentTypeProvisionConfig(
                agent_type.type_name.clone(),
            ));
        }
    }

    if !metadata.tools().is_empty()
        && metadata.known_exports().tool_guest_interface.as_deref()
            != Some("golem:tool/guest@0.1.0")
    {
        return Err(ComponentError::ToolsRequireSupportedGuestExport {
            found: metadata.known_exports().tool_guest_interface.clone(),
        });
    }

    for (name, tool_metadata) in metadata.tools() {
        tool_metadata
            .definition
            .name()
            .ok_or(ComponentError::MissingToolName)?;
        if let Err(errors) = validate_tool(&tool_metadata.definition) {
            return Err(ComponentError::InvalidTool {
                tool: name.to_string(),
                errors: errors.into_iter().map(|error| error.to_string()).collect(),
            });
        }
    }

    if !metadata.tool_middlewares().is_empty()
        && metadata
            .known_exports()
            .tool_middleware_guest_interface
            .as_deref()
            != Some("golem:tool/tool-middleware-guest@0.1.0")
    {
        return Err(ComponentError::ToolMiddlewaresRequireSupportedGuestExport {
            found: metadata
                .known_exports()
                .tool_middleware_guest_interface
                .clone(),
        });
    }
    for (name, middleware_metadata) in metadata.tool_middlewares() {
        if middleware_metadata.definition.name != name.as_str() {
            return Err(ComponentError::InvalidToolMiddleware {
                middleware: name.to_string(),
                errors: vec![format!(
                    "metadata key does not match definition name {:?}",
                    middleware_metadata.definition.name
                )],
            });
        }
        if let Err(errors) = validate_tool_middleware(&middleware_metadata.definition) {
            return Err(ComponentError::InvalidToolMiddleware {
                middleware: name.to_string(),
                errors: errors.into_iter().map(|error| error.to_string()).collect(),
            });
        }
    }

    Ok(())
}

fn validate_agent_config_declarations(agent_type: &AgentTypeSchema) -> Result<(), ComponentError> {
    for declaration in &agent_type.config {
        validate_agent_config_path(&agent_type.type_name, &declaration.path)?;
    }

    Ok(())
}

fn validate_agent_config_path(
    agent: &AgentTypeName,
    path: &[String],
) -> Result<(), ComponentError> {
    if path.iter().any(|segment| segment.contains('.')) {
        return Err(ComponentError::AgentConfigPathSegmentContainsDot {
            agent: agent.clone(),
            key: path.to_vec(),
        });
    }

    Ok(())
}

#[cfg(test)]
async fn store_initial_agent_file(
    initial_agent_files_service: &InitialAgentFilesService,
    decisions: &Decisions,
    environment: &Environment,
    data: Vec<u8>,
    auth: &AuthCtx,
) -> Result<InitialAgentFileUpload, ComponentError> {
    let size = data.len() as u64;
    let stream = data
        .map_item(|item| item.map_err(anyhow::Error::from))
        .map_error(anyhow::Error::from);
    store_initial_agent_file_stream(
        initial_agent_files_service,
        decisions,
        environment,
        stream,
        size,
        auth,
    )
    .await
}

/// Decides creating the component `component_name` in `environment`, in one decision on the
/// component: today's view check of the environment, whose refusal is "parent environment not
/// found", then today's create check of the component, whose refusal keeps its error.
async fn decide_component_creation(
    decisions: &Decisions,
    auth: &AuthCtx,
    environment: &Environment,
    component_name: &ComponentName,
) -> Result<(), ComponentError> {
    let view = environment_view_check(environment);
    decisions
        .decide_checks(
            auth,
            Operation::single(
                CatalogOperation::CreateComponent,
                Resource::None,
                component_target(environment, component_name),
            ),
            vec![
                view.clone(),
                component_check(
                    environment,
                    component_name,
                    ComponentVerb::Create,
                    ComponentResourcePattern::Any,
                ),
            ],
        )
        .await
        .map_err(|error| {
            hide_refusal(error, &view, || {
                ComponentError::ParentEnvironmentNotFound(environment.id)
            })
        })?;
    Ok(())
}

/// Stores an initial agent file for a later deployment of `environment`. Its one decision makes
/// today's checks: the environment's view, whose refusal is "parent environment not found", then
/// the environment's deploy.
async fn store_initial_agent_file_stream(
    initial_agent_files_service: &InitialAgentFilesService,
    decisions: &Decisions,
    environment: &Environment,
    stream: impl ReplayableStream<Item = Result<Vec<u8>, anyhow::Error>, Error = anyhow::Error>,
    size: u64,
    auth: &AuthCtx,
) -> Result<InitialAgentFileUpload, ComponentError> {
    decisions
        .decide_in_environment(
            auth,
            CatalogOperation::UploadInitialAgentFile,
            Resource::None,
            environment,
            vec![environment_check(environment, EnvironmentVerb::Deploy)],
            || ComponentError::ParentEnvironmentNotFound(environment.id),
        )
        .await?;

    let content_hash = initial_agent_files_service
        .put_if_not_exists(environment.id, stream)
        .await?;

    Ok(InitialAgentFileUpload { content_hash, size })
}

#[cfg(test)]
mod initial_agent_file_tests {
    use super::*;
    use futures::TryStreamExt;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::card::{
        ClassPermissionTarget, EffectiveSurface, EnvironmentResourcePattern, GrantSurface,
        PermissionTarget,
    };
    use golem_common::model::diff::Hash;
    use golem_common::model::environment::{EnvironmentName, EnvironmentRevision};
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use test_r::test;

    fn environment(id: EnvironmentId, name: &str) -> Environment {
        Environment {
            id,
            revision: EnvironmentRevision::INITIAL,
            application_id: ApplicationId::new(),
            application_name: ApplicationName::try_from("app").unwrap(),
            name: EnvironmentName::try_from(name).unwrap(),
            diff_model_version: 0,
            compatibility_check: false,
            tool_compatibility_mode: Default::default(),
            version_check: false,
            security_overrides: false,
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("owner@example.com"),
            current_deployment: None,
        }
    }

    fn auth_for(environment: &Environment, verbs: &[EnvironmentVerb]) -> AuthCtx {
        AuthCtx::agent_with_effective_surface(
            environment.owner_account_id,
            environment.owner_account_email.clone(),
            EffectiveSurface {
                source_card_ids: Vec::new(),
                lower: vec![GrantSurface {
                    positive: verbs
                        .iter()
                        .map(|verb| {
                            PermissionTarget::Environment(ClassPermissionTarget {
                                verb: Some(*verb),
                                owner: EnvironmentOwnerPattern::Environment {
                                    account: environment.owner_account_email.clone(),
                                    application: environment.application_name.clone(),
                                    environment: environment.name.clone(),
                                },
                                resource: EnvironmentResourcePattern::Any,
                            })
                        })
                        .collect(),
                    negative: Vec::new(),
                }],
                upper: Vec::new(),
            },
        )
    }

    #[test]
    async fn upload_requires_view_and_deploy_permission_and_stores_by_environment() {
        let files = InitialAgentFilesService::new(Arc::new(InMemoryBlobStorage::new()));
        let decisions = crate::services::decision::test_decisions();
        let allowed = environment(EnvironmentId::new(), "allowed");
        let other = environment(EnvironmentId::new(), "other");
        let content = b"remote tool bridge".to_vec();
        let upload = |environment: &Environment, auth: AuthCtx| {
            let files = &files;
            let decisions = &decisions;
            let environment = environment.clone();
            let content = content.clone();
            async move { store_initial_agent_file(files, decisions, &environment, content, &auth).await }
        };

        // Without the environment's view, the environment is not found, as today's read of it
        // answers; with the view but without deploy, the upload is refused.
        assert!(matches!(
            upload(&allowed, auth_for(&allowed, &[EnvironmentVerb::Deploy])).await,
            Err(ComponentError::ParentEnvironmentNotFound(id)) if id == allowed.id
        ));
        assert!(matches!(
            upload(&allowed, auth_for(&allowed, &[EnvironmentVerb::View])).await,
            Err(ComponentError::Unauthorized(_))
        ));
        assert!(matches!(
            upload(
                &other,
                auth_for(&allowed, &[EnvironmentVerb::View, EnvironmentVerb::Deploy])
            )
            .await,
            Err(ComponentError::ParentEnvironmentNotFound(id)) if id == other.id
        ));

        let uploaded = upload(
            &allowed,
            auth_for(&allowed, &[EnvironmentVerb::View, EnvironmentVerb::Deploy]),
        )
        .await
        .unwrap();

        assert_eq!(uploaded.size, content.len() as u64);
        assert_eq!(
            uploaded.content_hash,
            AgentFileContentHash(Hash::new(blake3::hash(&content)))
        );
        assert!(
            files
                .exists(allowed.id, uploaded.content_hash)
                .await
                .unwrap()
        );
        assert!(!files.exists(other.id, uploaded.content_hash).await.unwrap());
        let stored = files
            .get(allowed.id, uploaded.content_hash)
            .await
            .unwrap()
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(stored.concat(), content);
    }
}

#[cfg(test)]
mod component_creation_tests {
    use super::*;
    use golem_common::model::account::{AccountEmail, AccountId};
    use golem_common::model::application::{ApplicationId, ApplicationName};
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{EffectiveSurface, parse_permission};
    use golem_common::model::environment::{EnvironmentName, EnvironmentRevision};
    use golem_service_base::model::auth::audit::{
        AuditRecord, AuditSink, AuditSinkError, DecisionAudit,
    };
    use std::sync::Mutex;
    use test_r::test;

    /// Keeps every record it accepts.
    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<AuditRecord>>);

    #[async_trait::async_trait]
    impl AuditSink for RecordingSink {
        async fn record(&self, record: AuditRecord) -> Result<(), AuditSinkError> {
            self.0.lock().unwrap().push(record);
            Ok(())
        }
    }

    /// A component creation is one decision on the new component, with today's answers: a caller
    /// without the environment's view finds no environment, a caller without the create check
    /// gets a 403, and an allowed creation writes one record that names the component.
    #[test]
    async fn a_component_creation_is_decided_on_the_component() {
        let environment = Environment {
            id: EnvironmentId::new(),
            revision: EnvironmentRevision::INITIAL,
            application_id: ApplicationId::new(),
            application_name: ApplicationName::try_from("shop").unwrap(),
            name: EnvironmentName::try_from("dev").unwrap(),
            diff_model_version: 0,
            compatibility_check: false,
            tool_compatibility_mode: Default::default(),
            version_check: false,
            security_overrides: false,
            owner_account_id: AccountId::new(),
            owner_account_email: AccountEmail::new("acme"),
            current_deployment: None,
        };
        let component_name = ComponentName("cart".to_string());
        let sink = Arc::new(RecordingSink::default());
        let decisions = Decisions::new(
            "https://golem.test".parse().unwrap(),
            DecisionAudit::new(sink.clone(), std::time::Duration::from_secs(5)),
        );
        let view = "environment(acme/shop/dev) @ acme : view :";
        let create = "component(acme/shop/dev/cart) @ acme : create :";
        let auth = |grants: &[&str]| {
            let grants = grants
                .iter()
                .map(|grant| parse_permission(grant).unwrap())
                .collect::<Vec<_>>();
            let surface = EffectiveSurface::from_grants(
                &grants,
                &[],
                &[],
                &[],
                &RecipientPattern::parse("acme").unwrap(),
            )
            .unwrap();
            AuthCtx::agent_with_effective_surface(
                environment.owner_account_id,
                environment.owner_account_email.clone(),
                surface,
            )
        };

        assert!(matches!(
            decide_component_creation(&decisions, &auth(&[create]), &environment, &component_name)
                .await,
            Err(ComponentError::ParentEnvironmentNotFound(id)) if id == environment.id
        ));
        assert!(matches!(
            decide_component_creation(&decisions, &auth(&[view]), &environment, &component_name)
                .await,
            Err(ComponentError::Unauthorized(_))
        ));

        sink.0.lock().unwrap().clear();
        decide_component_creation(
            &decisions,
            &auth(&[view, create]),
            &environment,
            &component_name,
        )
        .await
        .unwrap();
        let records = sink.0.lock().unwrap().clone();
        assert_eq!(records.len(), 1, "an allowed creation writes one record");
        assert_eq!(records[0].operation, "create-component");
        assert_eq!(records[0].parts[0].target.kind, "component");
        assert_eq!(records[0].parts[0].target.id, "cart");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        prepare_agent_initial_card_for_minting, prepare_initial_card_for_minting,
        resolve_tool_deployment_metadata_for_creation, resolve_tool_files_for_update,
        resolve_tool_middleware_deployment_metadata_for_creation, tool_definitions_by_name,
        tool_middleware_definitions_by_name, tool_middleware_state_for_update,
        tool_state_for_update, validate_and_transform_config_entries,
        validate_component_metadata_invariants,
    };
    use crate::services::component::ComponentError;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::{AgentConfigSource, AgentFileContentHash, AgentTypeName};
    use golem_common::model::card::recipient::RecipientPattern;
    use golem_common::model::card::{
        CardId, DelegationCard, DelegationSurface, parse_permission, parse_polymorphic_permission,
        permission_envelopes_for_recipient_patterns,
    };
    use golem_common::model::component::{
        AgentFileOptions, AgentFilePath, AgentFilePermissions, AgentTypeInitialPermissions,
        ArchiveFilePath, ConfigBindingDto, ToolDeploymentConfigCreation,
        ToolProvisionConfigCreation,
    };
    use golem_common::model::component_metadata::{
        ComponentMetadata, ConfigBinding, ConfigBindingSource, KnownExports,
    };
    use golem_common::model::json::NormalizedJsonValue;
    use golem_common::model::tool::{ToolDeploymentMetadata, ToolName, ToolProvisionConfig};
    use golem_common::model::tool_middleware::{
        ToolMiddlewareDeploymentMetadata, ToolMiddlewareName,
    };
    use golem_common::schema::agent::AgentConfigDeclarationSchema;
    use golem_common::schema::tool::{
        CommandNode, CommandTree, Doc, Globals, Tool, ToolMiddleware, ToolMiddlewareScope,
    };
    use golem_common::schema::{SchemaGraph, SchemaType};
    use std::collections::{BTreeMap, HashMap};
    use test_r::test;

    fn binding_value(binding: &ConfigBinding) -> &golem_common::schema::SchemaValue {
        let ConfigBindingSource::Static(value) = &binding.value_source;
        value.value()
    }

    #[test]
    fn a_component_cannot_install_itself_as_its_oplog_processor() {
        use super::{ComponentName, refuse_self_installation};
        use golem_common::model::component::PluginPriority;
        use golem_common::model::component::{
            PluginComponentSource, PluginInstallation, PluginInstallationSource,
        };

        let installation = |processor: &str| PluginInstallation {
            installation_name: "audit".to_string(),
            source: PluginInstallationSource::Component(PluginComponentSource {
                component_name: ComponentName(processor.to_string()),
            }),
            priority: PluginPriority(0),
            parameters: Default::default(),
        };
        let component = ComponentName("pkg:processor".to_string());

        assert!(refuse_self_installation(&component, [&installation("pkg:other")]).is_ok());
        assert!(matches!(
            refuse_self_installation(&component, [&installation("pkg:processor")]),
            Err(ComponentError::InvalidComponentConfig(_))
        ));
    }

    #[test]
    fn staged_defaults_preserve_supplied_values_and_required_groups() {
        use golem_common::model::agent::{AgentMode, Snapshotting};
        use golem_common::schema::agent::{AgentConstructorSchema, AgentTypeKind, InputSchema};
        use golem_common::schema::{AgentTypeSchema, SchemaValue};
        use golem_schema::Empty;

        let mut schema = AgentTypeSchema {
            kind: AgentTypeKind::Regular,
            type_name: AgentTypeName("Owner".into()),
            description: String::new(),
            source_language: String::new(),
            serial: true,
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters([]),
            },
            methods: vec![],
            dependencies: vec![],
            mode: AgentMode::Durable,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config: vec![AgentConfigDeclarationSchema {
                source: AgentConfigSource::Local,
                path: vec!["feature".into(), "enabled".into()],
                value_type: SchemaType::bool(),
                default_value: Some(SchemaValue::Bool(false)),
            }],
            a2a: None,
        };
        let mut supplied = schema.config[0].clone();
        supplied.path = vec!["feature".into(), "other".into()];
        supplied.default_value = None;
        schema.config.push(supplied);
        assert!(
            validate_and_transform_config_entries(&schema, vec![])
                .unwrap()
                .is_empty()
        );
        let entries = validate_and_transform_config_entries(
            &schema,
            vec![ConfigBindingDto {
                path: vec!["feature".into(), "other".into()],
                value: NormalizedJsonValue::new(serde_json::json!(true)),
                origins: None,
            }],
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        let default = entries
            .iter()
            .find(|entry| entry.path == schema.config[0].path)
            .unwrap();
        assert_eq!(binding_value(default), &SchemaValue::Bool(false));

        // Explicitly resubmitted values take precedence over changed code defaults.
        schema.config[0].default_value = Some(SchemaValue::Bool(true));
        let retained = validate_and_transform_config_entries(
            &schema,
            entries.into_iter().map(ConfigBindingDto::from).collect(),
        )
        .unwrap();
        assert_eq!(
            binding_value(
                retained
                    .iter()
                    .find(|entry| entry.path == schema.config[0].path)
                    .unwrap()
            ),
            &SchemaValue::Bool(false)
        );

        let fresh = validate_and_transform_config_entries(
            &schema,
            vec![ConfigBindingDto {
                path: vec!["feature".into(), "other".into()],
                value: NormalizedJsonValue::new(serde_json::json!(true)),
                origins: None,
            }],
        )
        .unwrap();
        assert_eq!(
            binding_value(
                fresh
                    .iter()
                    .find(|entry| entry.path == schema.config[0].path)
                    .unwrap()
            ),
            &SchemaValue::Bool(true)
        );

        schema.config[0].path = vec!["enabled".into()];
        let reapplied = validate_and_transform_config_entries(&schema, vec![]).unwrap();
        assert_eq!(reapplied.len(), 1);
        assert_eq!(binding_value(&reapplied[0]), &SchemaValue::Bool(true));

        schema.config[0].default_value = Some(SchemaValue::String("not a bool".into()));
        assert!(validate_and_transform_config_entries(&schema, vec![]).is_err());
    }

    fn parent_surface(parent_id: CardId) -> DelegationSurface {
        let defaults = AgentTypeInitialPermissions::default_for_recipient(RecipientPattern::Any)
            .to_polymorphic_card();
        let card = DelegationCard {
            source_card_id: Some(parent_id),
            lower_positive: permission_envelopes_for_recipient_patterns(&defaults.lower_positive)
                .unwrap(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
        };
        DelegationSurface { cards: vec![card] }
    }

    const EXTERNAL_OWNER_RECIPIENT: &str =
        "owner@example.com/app/prod/component/~external-tool-owner";
    const COMPONENT_AGENTS: &str = "owner@example.com/app/prod/component/*";

    fn external_owner_attenuation_surface(lower: bool) -> DelegationSurface {
        let positive = parse_permission(&format!(
            "agent({COMPONENT_AGENTS}) @ {EXTERNAL_OWNER_RECIPIENT} : invoke : *"
        ))
        .unwrap();
        let negative = parse_permission(&format!(
            "agent({COMPONENT_AGENTS}) @ {EXTERNAL_OWNER_RECIPIENT} : delete :"
        ))
        .unwrap();
        DelegationSurface {
            cards: vec![DelegationCard {
                source_card_id: Some(CardId::new()),
                lower_positive: if lower {
                    vec![positive.clone()]
                } else {
                    Vec::new()
                },
                lower_negative: if lower {
                    vec![negative.clone()]
                } else {
                    Vec::new()
                },
                upper_positive: if lower { Vec::new() } else { vec![positive] },
                upper_negative: if lower { Vec::new() } else { vec![negative] },
            }],
        }
    }

    fn external_owner_initial_permissions(
        lower: bool,
        concrete_negative: bool,
    ) -> AgentTypeInitialPermissions {
        let positive = parse_polymorphic_permission(&format!(
            "agent(?agent) @ {EXTERNAL_OWNER_RECIPIENT} : invoke : *"
        ))
        .unwrap();
        let negative_owner = if concrete_negative {
            COMPONENT_AGENTS
        } else {
            "?agent"
        };
        let negative = parse_polymorphic_permission(&format!(
            "agent({negative_owner}) @ {EXTERNAL_OWNER_RECIPIENT} : delete :"
        ))
        .unwrap();
        if lower {
            AgentTypeInitialPermissions::from_patterns(
                vec![positive],
                vec![negative],
                Vec::new(),
                Vec::new(),
            )
        } else {
            AgentTypeInitialPermissions::from_patterns(
                Vec::new(),
                Vec::new(),
                vec![positive],
                vec![negative],
            )
        }
    }

    fn tool(name: &str, version: &str) -> Tool {
        Tool {
            version: version.to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![CommandNode {
                    name: name.to_string(),
                    aliases: Vec::new(),
                    doc: Doc::default(),
                    http: None,
                    globals: Globals::default(),
                    subcommands: Vec::new(),
                    body: None,
                }],
            },
            schema: SchemaGraph::empty(),
        }
    }

    fn deployment_metadata(definition: Tool) -> ToolDeploymentMetadata {
        ToolDeploymentMetadata {
            definition,
            configuration: golem_common::model::tool::ToolDeclarationConfig {
                provision: ToolProvisionConfig::default(),
                binding: Default::default(),
                initial_permissions: Default::default(),
                tools: Default::default(),
            },
            components: Default::default(),
            agents: Default::default(),
        }
    }

    fn middleware(name: &str, version: &str) -> ToolMiddleware {
        ToolMiddleware {
            name: name.to_string(),
            version: version.to_string(),
            aliases: Vec::new(),
            doc: Doc::default(),
            parameter_schema: SchemaGraph::empty(),
            scope: ToolMiddlewareScope::Universal,
        }
    }

    fn middleware_metadata(definition: ToolMiddleware) -> ToolMiddlewareDeploymentMetadata {
        ToolMiddlewareDeploymentMetadata {
            definition,
            provision: ToolProvisionConfig::default(),
        }
    }

    #[test]
    fn agent_initial_card_inherits_parent_ids_from_creator_surface() {
        let parent_id = CardId::new();
        let initial_permission =
            AgentTypeInitialPermissions::default_for_recipient(RecipientPattern::Any);

        let card = prepare_agent_initial_card_for_minting(
            &AgentTypeName("Cart".to_string()),
            &initial_permission,
            &parent_surface(parent_id),
        )
        .unwrap();

        assert_eq!(card.parent_ids, vec![parent_id]);
    }

    #[test]
    fn agent_initial_card_must_be_subsumed_by_creator_surface() {
        let initial_permission =
            AgentTypeInitialPermissions::default_for_recipient(RecipientPattern::Any);
        let empty_surface = DelegationSurface::default();

        let error = prepare_agent_initial_card_for_minting(
            &AgentTypeName("Cart".to_string()),
            &initial_permission,
            &empty_surface,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            ComponentError::InvalidAgentInitialPermissionCard { .. }
        ));
    }

    #[test]
    fn component_initial_card_uses_creator_attenuation_and_delegation() {
        let parent_id = CardId::new();
        let initial_permission =
            AgentTypeInitialPermissions::default_for_recipient(RecipientPattern::Any);

        let card =
            prepare_initial_card_for_minting(&initial_permission, &parent_surface(parent_id))
                .unwrap();
        assert_eq!(card.parent_ids, vec![parent_id]);

        let error =
            prepare_initial_card_for_minting(&initial_permission, &DelegationSurface::default())
                .unwrap_err();
        assert!(error.contains("not allowed by the creator's cards"));
    }

    #[test]
    fn initial_card_tool_grants_require_primary_names_in_every_bound() {
        for bound in ["lowerBound", "upperBound"] {
            for polarity in ["positive", "negative"] {
                for (resource, valid) in [
                    ("status --short --cwd=/workspace/**", true),
                    ("status -sz", false),
                ] {
                    let mut json =
                        serde_json::to_value(AgentTypeInitialPermissions::default()).unwrap();
                    json[bound][polarity] =
                        serde_json::json!([format!("tool(*/*/*/*) @ * : invoke : {resource}")]);
                    assert_eq!(
                        serde_json::from_value::<AgentTypeInitialPermissions>(json).is_ok(),
                        valid,
                        "{bound} {polarity} {resource}"
                    );
                }
            }
        }
    }

    #[test]
    fn initial_card_keeps_slot_negatives_without_using_them_as_proof() {
        for lower in [true, false] {
            let initial = external_owner_initial_permissions(lower, false);
            let mut surface = external_owner_attenuation_surface(lower);
            surface.cards[0].lower_negative.clear();
            surface.cards[0].upper_negative.clear();
            let card = prepare_initial_card_for_minting(&initial, &surface).unwrap();
            assert_eq!(card.lower_negative, initial.lower_bound.negative);
            assert_eq!(card.upper_negative, initial.upper_bound.negative);
        }
    }

    #[test]
    fn component_initial_card_lower_negative_does_not_widen_external_owner_agent() {
        let relative = external_owner_initial_permissions(true, false);
        assert!(
            prepare_initial_card_for_minting(&relative, &external_owner_attenuation_surface(true),)
                .is_err()
        );

        let concrete = external_owner_initial_permissions(true, true);
        let card =
            prepare_initial_card_for_minting(&concrete, &external_owner_attenuation_surface(true))
                .unwrap();
        assert_eq!(card.lower_negative, concrete.lower_bound.negative);
    }

    #[test]
    fn component_initial_card_upper_negative_does_not_widen_external_owner_agent() {
        let relative = external_owner_initial_permissions(false, false);
        assert!(prepare_initial_card_for_minting(
            &relative,
            &external_owner_attenuation_surface(false),
        )
        .is_err());

        let concrete = external_owner_initial_permissions(false, true);
        let card =
            prepare_initial_card_for_minting(&concrete, &external_owner_attenuation_surface(false))
                .unwrap();
        assert_eq!(card.upper_negative, concrete.upper_bound.negative);
    }

    #[test]
    fn tool_definitions_reject_duplicate_names() {
        let error =
            tool_definitions_by_name(vec![tool("grep", "1"), tool("grep", "2")]).unwrap_err();

        assert!(matches!(error, ComponentError::DuplicateToolName(_)));
    }

    #[test]
    fn tool_creation_uses_explicit_sources_and_does_not_select_unrequested_exports() {
        let grep = tool("grep", "1");
        let grep_name = ToolName::try_from("grep").unwrap();

        let unselected = resolve_tool_deployment_metadata_for_creation(
            vec![grep.clone()],
            BTreeMap::new(),
            &HashMap::new(),
            &super::ResolvedPluginSources::default(),
            AccountId::new(),
        )
        .unwrap();
        assert!(unselected.is_empty());

        let orphan = resolve_tool_deployment_metadata_for_creation(
            Vec::new(),
            BTreeMap::from([(
                grep_name.clone(),
                ToolDeploymentConfigCreation {
                    tool: grep_name.clone(),
                    provision: ToolProvisionConfigCreation {
                        config: NormalizedJsonValue::new(serde_json::json!({})),
                        env: BTreeMap::new(),
                        plugin_installations: Vec::new(),
                        files: BTreeMap::new(),
                    },
                    binding: Default::default(),
                    initial_permissions: Default::default(),
                    components: Default::default(),
                    agents: Default::default(),
                },
            )]),
            &HashMap::new(),
            &super::ResolvedPluginSources::default(),
            AccountId::new(),
        )
        .unwrap_err();
        assert!(matches!(
            orphan,
            ComponentError::UndeclaredToolInDeploymentConfig(name) if name == grep_name
        ));
    }

    fn declaration_config(source: &str, marker: &str) -> ToolDeploymentConfigCreation {
        ToolDeploymentConfigCreation {
            tool: ToolName::try_from(source).unwrap(),
            provision: ToolProvisionConfigCreation {
                config: NormalizedJsonValue::new(serde_json::json!({"marker": marker})),
                env: BTreeMap::from([("MARKER".into(), marker.into())]),
                plugin_installations: Vec::new(),
                files: BTreeMap::new(),
            },
            binding: golem_common::model::tool::ToolBindingInput {
                parameters: NormalizedJsonValue::new(serde_json::json!({"marker": marker})),
                ..Default::default()
            },
            initial_permissions: Default::default(),
            components: [super::ComponentName(format!("component-{marker}"))].into(),
            agents: [AgentTypeName(format!("Agent{marker}"))].into(),
        }
    }

    fn declaration_update(source: Option<&str>) -> super::ToolDeploymentConfigUpdate {
        super::ToolDeploymentConfigUpdate {
            tool: source.map(|name| ToolName::try_from(name).unwrap()),
            provision: None,
            binding: None,
            initial_permissions: None,
            components: None,
            agents: None,
        }
    }

    #[test]
    fn tool_creation_keeps_two_independent_declarations_of_one_source() {
        let first = ToolName::try_from("first").unwrap();
        let second = ToolName::try_from("second").unwrap();
        let mut first_config = declaration_config("grep", "first");
        first_config.initial_permissions = external_owner_initial_permissions(true, false);
        let second_config = declaration_config("grep", "second");
        let metadata = resolve_tool_deployment_metadata_for_creation(
            vec![tool("grep", "1"), tool("other", "2")],
            BTreeMap::from([
                (first.clone(), first_config.clone()),
                (second.clone(), second_config.clone()),
            ]),
            &HashMap::new(),
            &super::ResolvedPluginSources::default(),
            AccountId::new(),
        )
        .unwrap();
        assert_eq!(metadata.len(), 2);
        for (name, config) in [(first, first_config), (second, second_config)] {
            let actual = &metadata[&name];
            assert_eq!(actual.definition, tool("grep", "1"));
            assert_eq!(
                actual.configuration.provision.config,
                config.provision.config
            );
            assert_eq!(actual.configuration.provision.env, config.provision.env);
            assert_eq!(actual.configuration.binding, config.binding);
            assert_eq!(
                actual.configuration.initial_permissions,
                config.initial_permissions
            );
            assert_eq!(actual.components, config.components);
            assert_eq!(actual.agents, config.agents);
        }

        // A sole definition is not a fallback for a missing explicitly selected source.
        assert!(matches!(
            resolve_tool_deployment_metadata_for_creation(
                vec![tool("grep", "1")],
                BTreeMap::from([(
                    ToolName::try_from("alias").unwrap(),
                    declaration_config("missing", "x")
                )]),
                &HashMap::new(),
                &super::ResolvedPluginSources::default(),
                AccountId::new(),
            ),
            Err(ComponentError::UndeclaredToolInDeploymentConfig(_))
        ));
    }

    #[test]
    fn tool_update_preserves_aliases_by_source_and_removes_unselected_declarations() {
        let first = ToolName::try_from("first").unwrap();
        let second = ToolName::try_from("second").unwrap();
        let gone = ToolName::try_from("gone").unwrap();
        let existing = BTreeMap::from([
            (first.clone(), deployment_metadata(tool("grep", "1"))),
            (second.clone(), deployment_metadata(tool("grep", "1"))),
            (gone.clone(), deployment_metadata(tool("old", "1"))),
        ]);
        let (_, preserved) = tool_state_for_update(&existing, None, None).unwrap();
        assert_eq!(preserved, existing);
        let (_, replaced) = tool_state_for_update(
            &existing,
            Some(vec![tool("grep", "2"), tool("unused", "1")]),
            None,
        )
        .unwrap();
        assert_eq!(replaced.len(), 2);
        assert!(!replaced.contains_key(&gone));
        for name in [&first, &second] {
            assert_eq!(replaced[name].definition, tool("grep", "2"));
            assert_eq!(replaced[name].configuration, existing[name].configuration);
        }
        let updates = BTreeMap::from([(second.clone(), declaration_update(None))]);
        let (_, selected) = tool_state_for_update(&existing, None, Some(&updates)).unwrap();
        assert_eq!(
            selected,
            BTreeMap::from([(
                second,
                existing[&ToolName::try_from("second").unwrap()].clone()
            )])
        );
        assert!(
            tool_state_for_update(&existing, None, Some(&BTreeMap::new()))
                .unwrap()
                .1
                .is_empty()
        );
    }

    #[test]
    fn tool_update_reselects_source_and_changes_reachability_without_copying_configuration() {
        let alias = ToolName::try_from("alias").unwrap();
        let mut existing = deployment_metadata(tool("grep", "1"));
        existing
            .configuration
            .provision
            .env
            .insert("KEEP".into(), "value".into());
        existing
            .components
            .insert(super::ComponentName("old-component".into()));
        let definitions = tool_definitions_by_name(vec![tool("find", "2")]).unwrap();
        let mut update = declaration_update(Some("find"));
        update.components = Some(Default::default());
        update.agents = Some([AgentTypeName("NewAgent".into())].into());
        let definition = super::selected_tool_definition_for_update(
            &alias,
            &definitions,
            Some(&existing),
            &update,
        )
        .unwrap();
        let actual = super::updated_tool_deployment_metadata(
            &alias,
            definition,
            Some(existing.clone()),
            update,
            existing.configuration.provision.clone(),
        )
        .unwrap();
        assert_eq!(actual.definition, tool("find", "2"));
        assert_eq!(actual.configuration, existing.configuration);
        assert!(actual.components.is_empty());
        assert_eq!(actual.agents, [AgentTypeName("NewAgent".into())].into());

        assert!(
            super::selected_tool_definition_for_update(
                &alias,
                &definitions,
                None,
                &declaration_update(None)
            )
            .is_err()
        );
        assert!(
            super::selected_tool_definition_for_update(
                &alias,
                &definitions,
                Some(&existing),
                &declaration_update(Some("missing"))
            )
            .is_err()
        );
        let mut update = declaration_update(Some("find"));
        update.binding = Some(actual.configuration.binding.clone());
        update.initial_permissions = Some(actual.configuration.initial_permissions.clone());
        let added = super::updated_tool_deployment_metadata(
            &alias,
            actual.definition.clone(),
            None,
            update,
            ToolProvisionConfig::default(),
        )
        .unwrap();
        assert_eq!(added.definition, tool("find", "2"));
        assert_eq!(added.configuration.binding, actual.configuration.binding);
    }

    #[test]
    fn tool_update_distinguishes_omitted_and_explicit_empty_replacement() {
        let name = ToolName::try_from("grep").unwrap();
        let existing = BTreeMap::from([(name.clone(), deployment_metadata(tool("grep", "1")))]);

        let (preserved_definitions, preserved_metadata) =
            tool_state_for_update(&existing, None, None).unwrap();
        assert_eq!(preserved_definitions.len(), 1);
        assert_eq!(preserved_metadata, existing);

        let (cleared_definitions, cleared_metadata) =
            tool_state_for_update(&existing, Some(Vec::new()), None).unwrap();
        assert!(cleared_definitions.is_empty());
        assert!(cleared_metadata.is_empty());

        let (replaced_definitions, replaced_metadata) =
            tool_state_for_update(&existing, Some(vec![tool("grep", "2")]), None).unwrap();
        assert_eq!(replaced_definitions[&name].version, "2");
        assert_eq!(replaced_metadata[&name].definition.version, "2");
        assert_eq!(
            replaced_metadata[&name].configuration.provision,
            ToolProvisionConfig::default()
        );
    }

    #[test]
    fn tool_middleware_creation_persists_exact_descriptors_and_rejects_duplicates() {
        let definition = middleware("audit", "1.0.0");
        let name = ToolMiddlewareName::try_from("audit").unwrap();
        let metadata = resolve_tool_middleware_deployment_metadata_for_creation(
            vec![definition.clone()],
            BTreeMap::from([(
                name.clone(),
                ToolProvisionConfigCreation {
                    config: NormalizedJsonValue::new(serde_json::json!({})),
                    env: BTreeMap::new(),
                    plugin_installations: Vec::new(),
                    files: BTreeMap::new(),
                },
            )]),
            &HashMap::new(),
            &super::ResolvedPluginSources::default(),
            AccountId::new(),
        )
        .unwrap();
        assert_eq!(metadata[&name].definition, definition);

        assert!(matches!(
            tool_middleware_definitions_by_name(vec![
                middleware("audit", "1"),
                middleware("audit", "2"),
            ]),
            Err(ComponentError::DuplicateToolMiddlewareName(_))
        ));
    }

    #[test]
    fn tool_middleware_update_distinguishes_omitted_and_explicit_empty_replacement() {
        let name = ToolMiddlewareName::try_from("audit").unwrap();
        let existing =
            BTreeMap::from([(name.clone(), middleware_metadata(middleware("audit", "1")))]);
        assert_eq!(
            tool_middleware_state_for_update(&existing, None).unwrap().1,
            existing
        );
        let cleared = tool_middleware_state_for_update(&existing, Some(Vec::new())).unwrap();
        assert!(cleared.0.is_empty() && cleared.1.is_empty());
        let replaced =
            tool_middleware_state_for_update(&existing, Some(vec![middleware("audit", "2")]))
                .unwrap();
        assert_eq!(replaced.1[&name].definition.version, "2");
    }

    #[test]
    fn middleware_metadata_requires_guest_export_but_pure_components_do_not() {
        let name = ToolMiddlewareName::try_from("audit").unwrap();
        let middlewares = BTreeMap::from([(name, middleware_metadata(middleware("audit", "1")))]);
        let missing_guest = ComponentMetadata::from_parts_with_tools_and_middlewares(
            KnownExports::default(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            middlewares,
        );
        assert!(matches!(
            validate_component_metadata_invariants(&missing_guest),
            Err(ComponentError::ToolMiddlewaresRequireSupportedGuestExport { .. })
        ));

        let pure = ComponentMetadata::from_parts(
            KnownExports::default(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
        );
        validate_component_metadata_invariants(&pure).unwrap();
    }

    #[test]
    fn tool_metadata_requires_exact_supported_guest_export() {
        let name = ToolName::try_from("alias").unwrap();
        let tools = BTreeMap::from([(name, deployment_metadata(tool("grep", "1")))]);

        for export in [None, Some("golem:tool/guest@0.2.0".to_string())] {
            let metadata = ComponentMetadata::from_parts_with_tools(
                KnownExports {
                    tool_guest_interface: export,
                    ..KnownExports::default()
                },
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                tools.clone(),
            );
            assert!(matches!(
                validate_component_metadata_invariants(&metadata),
                Err(ComponentError::ToolsRequireSupportedGuestExport { .. })
            ));
        }

        let metadata = ComponentMetadata::from_parts_with_tools(
            KnownExports {
                tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
                ..KnownExports::default()
            },
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
            tools,
        );
        validate_component_metadata_invariants(&metadata).unwrap();
    }

    #[test]
    fn tool_file_update_rejects_duplicate_targets() {
        let target_path = AgentFilePath::from_abs_str("/config.json").unwrap();
        let update = golem_common::model::component::ToolProvisionConfigUpdate {
            config: None,
            env: None,
            plugin_updates: Vec::new(),
            files_to_add_or_update: BTreeMap::from([
                (
                    ArchiveFilePath::from_abs_str("/first.json").unwrap(),
                    AgentFileOptions {
                        target_path: target_path.clone(),
                        permissions: AgentFilePermissions::ReadOnly,
                    },
                ),
                (
                    ArchiveFilePath::from_abs_str("/second.json").unwrap(),
                    AgentFileOptions {
                        target_path,
                        permissions: AgentFilePermissions::ReadOnly,
                    },
                ),
            ]),
            files_to_remove: Vec::new(),
            file_permission_updates: BTreeMap::new(),
        };
        let uploaded_files = HashMap::from([
            (
                ArchiveFilePath::from_abs_str("/first.json").unwrap(),
                (
                    AgentFileContentHash(golem_common::model::diff::Hash::empty()),
                    1,
                ),
            ),
            (
                ArchiveFilePath::from_abs_str("/second.json").unwrap(),
                (
                    AgentFileContentHash(golem_common::model::diff::Hash::empty()),
                    1,
                ),
            ),
        ]);

        assert!(matches!(
            resolve_tool_files_for_update(
                &ToolName::try_from("grep").unwrap(),
                Vec::new(),
                &update,
                &uploaded_files,
            ),
            Err(ComponentError::ConflictingToolFileTarget { .. })
        ));
    }
}

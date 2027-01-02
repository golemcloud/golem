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

use super::DeployValidationError;
use super::authorize_environment_permission;
use super::deployment_context::DeploymentContext;
use super::router_file_index::prepare_router_file_indexes;
use crate::repo::deployment::DeploymentRepo;
use crate::repo::model::card::CardRecord;
use crate::repo::model::deployment::{
    DeployRepoError, DeploymentRevisionCreationRecord, PreparedAgentType,
};
use crate::services::agent_secret::{AgentSecretError, AgentSecretService};
use crate::services::card::prepare_initial_card_for_minting;
use crate::services::component::{ComponentError, ComponentService, ComponentWriteService};
use crate::services::decision::{Decisions, environment_target};
use crate::services::deployment::deploy_validation_error::format_validation_errors;
use crate::services::deployment::environment_check;
use crate::services::environment::{EnvironmentError, EnvironmentService};
use crate::services::environment_tool_grant::{
    EnvironmentToolGrantError, EnvironmentToolGrantService,
};
use crate::services::environment_tool_middleware_grant::{
    EnvironmentToolMiddlewareGrantError, EnvironmentToolMiddlewareGrantService,
};
use crate::services::http_api_deployment::{HttpApiDeploymentError, HttpApiDeploymentService};
use crate::services::mcp_deployment::{McpDeploymentError, McpDeploymentService};
use crate::services::mcp_import::McpImportResolver;
use crate::services::native_tool_catalog::NativeToolCatalog;
use crate::services::registry_change_notifier::{
    RegistryChangeNotifier, RequiresNotificationSignalExt,
};
use crate::services::resource_definition::{ResourceDefinitionError, ResourceDefinitionService};
use crate::services::retry_policy::{RetryPolicyError, RetryPolicyService};
use crate::services::security_scheme::SecuritySchemeService;
use crate::services::tool_middleware_release::{
    ToolMiddlewareReleaseError, ToolMiddlewareReleaseService,
};
use crate::services::tool_release::{ToolReleaseError, ToolReleaseService};
use futures::TryFutureExt;
use golem_common::model::account::AccountId;
use golem_common::model::agent::schema_evolution::{
    SchemaEvolutionError, constructor_key_schema, validate_constructor_evolution,
};
use golem_common::model::authority::{CatalogOperation, Operation, Resource};
use golem_common::model::card::EnvironmentVerb;
use golem_common::model::component::{InstalledPlugin, PluginInstallationId};
use golem_common::model::deployment::{CurrentDeployment, DeploymentRevision, DeploymentRollback};
use golem_common::model::diff;
use golem_common::model::environment::Environment;
use golem_common::model::mcp_import::{McpImport, McpImportCredential};
use golem_common::model::security_scheme::SecuritySchemeName;
use golem_common::model::tool::{DEFAULT_TOOLS, ToolName, ToolSource};
use golem_common::model::tool_middleware::compile::compile_tool_middleware_chains;
use golem_common::model::{
    deployment::{Deployment, DeploymentCreation},
    environment::EnvironmentId,
};
use golem_common::schema::AgentTypeSchema;
use golem_common::schema::graph::SchemaGraph;
use golem_common::{SafeDisplay, error_forwarding};
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use golem_service_base::repo::{Blob, RepoError};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum DeploymentWriteError {
    #[error("Parent environment {0} not found")]
    ParentEnvironmentNotFound(EnvironmentId),
    #[error("Deployment {0} not found in the environment")]
    DeploymentNotFound(DeploymentRevision),
    #[error("Environment has not yet been deployed")]
    EnvironmentNotYetDeployed,
    #[error("Concurrent deployment attempt")]
    ConcurrentDeployment,
    #[error("Environment type ID space exhausted")]
    TypeIdSpaceExhausted,
    #[error("Duplicate router initial-file target path")]
    DuplicateRouterFileTarget,
    #[error("Requested deployment would not have any changes compared to current deployment")]
    NoOpDeployment,
    #[error("Provided deployment version {version} already exists in this environment")]
    VersionAlreadyExists { version: String },
    #[error("Deployment validation failed:\n{errors}", errors=format_validation_errors(.0.as_slice()))]
    DeploymentValidationFailed(Vec<DeployValidationError>),
    #[error(
        "Deployment hash mismatch: requested hash: {requested_hash}, actual hash: {actual_hash}"
    )]
    DeploymentHashMismatch {
        requested_hash: diff::Hash,
        actual_hash: diff::Hash,
    },
    #[error("Tool release coordinate exists with different immutable metadata")]
    ToolReleaseImmutableConflict,
    #[error("A de-published tool release must be restored explicitly before publication")]
    ToolReleaseDePublishedConflict,
    #[error("Tool middleware release coordinate exists with different immutable metadata")]
    ToolMiddlewareReleaseImmutableConflict,
    #[error(
        "A de-published tool middleware release must be restored explicitly before publication"
    )]
    ToolMiddlewareReleaseDePublishedConflict,
    #[error("Native tool declaration '{tool_name}' is invalid: {reason}")]
    InvalidNativeToolDeclaration { tool_name: ToolName, reason: String },
    #[error("Duplicate remote tool name '{0}'")]
    DuplicateRemoteToolName(golem_common::model::tool::ToolName),
    #[error("Invalid processor installations for '{owner}': {reason}")]
    InvalidProcessorInstallations { owner: String, reason: String },
    #[error(transparent)]
    ToolPublication(#[from] ToolReleaseError),
    #[error(transparent)]
    ToolMiddlewarePublication(#[from] ToolMiddlewareReleaseError),
    #[error(transparent)]
    Unauthorized(#[from] AuthorizationError),
    #[error(transparent)]
    InternalError(#[from] anyhow::Error),
}

impl SafeDisplay for DeploymentWriteError {
    fn to_safe_string(&self) -> String {
        match self {
            Self::ParentEnvironmentNotFound(_) => self.to_string(),
            Self::DeploymentNotFound(_) => self.to_string(),
            Self::EnvironmentNotYetDeployed => self.to_string(),
            Self::DeploymentHashMismatch { .. } => self.to_string(),
            Self::DeploymentValidationFailed(_) => self.to_string(),
            Self::ConcurrentDeployment => self.to_string(),
            Self::TypeIdSpaceExhausted => self.to_string(),
            Self::DuplicateRouterFileTarget => self.to_string(),
            Self::VersionAlreadyExists { .. } => self.to_string(),
            Self::NoOpDeployment => self.to_string(),
            Self::ToolReleaseImmutableConflict => self.to_string(),
            Self::ToolReleaseDePublishedConflict => self.to_string(),
            Self::ToolMiddlewareReleaseImmutableConflict => self.to_string(),
            Self::ToolMiddlewareReleaseDePublishedConflict => self.to_string(),
            Self::InvalidNativeToolDeclaration { .. } => self.to_string(),
            Self::DuplicateRemoteToolName(_) => self.to_string(),
            Self::InvalidProcessorInstallations { .. } => self.to_string(),
            Self::ToolPublication(inner) => inner.to_safe_string(),
            Self::ToolMiddlewarePublication(inner) => inner.to_safe_string(),
            Self::Unauthorized(inner) => inner.to_safe_string(),
            Self::InternalError(_) => "Internal error".to_string(),
        }
    }
}

error_forwarding!(
    DeploymentWriteError,
    RepoError,
    EnvironmentError,
    DeployRepoError,
    ComponentError,
    HttpApiDeploymentError,
    McpDeploymentError,
    AgentSecretError,
    ResourceDefinitionError,
    RetryPolicyError,
    EnvironmentToolGrantError,
    EnvironmentToolMiddlewareGrantError
);

pub struct DeploymentWriteService {
    environment_service: Arc<EnvironmentService>,
    deployment_repo: Arc<dyn DeploymentRepo>,
    component_service: Arc<ComponentService>,
    component_write_service: Arc<ComponentWriteService>,
    http_api_deployment_service: Arc<HttpApiDeploymentService>,
    mcp_deployment_service: Arc<McpDeploymentService>,
    agent_secrets_service: Arc<AgentSecretService>,
    registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
    security_scheme_service: Arc<SecuritySchemeService>,
    resource_definition_service: Arc<ResourceDefinitionService>,
    retry_policy_service: Arc<RetryPolicyService>,
    environment_tool_grant_service: Arc<EnvironmentToolGrantService>,
    tool_release_service: Arc<ToolReleaseService>,
    environment_tool_middleware_grant_service: Arc<EnvironmentToolMiddlewareGrantService>,
    tool_middleware_release_service: Arc<ToolMiddlewareReleaseService>,
    native_tool_catalog: Arc<NativeToolCatalog>,
    mcp_import_resolver: Arc<McpImportResolver>,
    stream_limits: crate::config::DurableStreamRouteLimits,
    decisions: Decisions,
}

impl DeploymentWriteService {
    pub fn new(
        environment_service: Arc<EnvironmentService>,
        deployment_repo: Arc<dyn DeploymentRepo>,
        component_service: Arc<ComponentService>,
        component_write_service: Arc<ComponentWriteService>,
        http_api_deployment_service: Arc<HttpApiDeploymentService>,
        mcp_deployment_service: Arc<McpDeploymentService>,
        agent_secrets_service: Arc<AgentSecretService>,
        registry_change_notifier: Arc<dyn RegistryChangeNotifier>,
        security_scheme_service: Arc<SecuritySchemeService>,
        resource_definition_service: Arc<ResourceDefinitionService>,
        retry_policy_service: Arc<RetryPolicyService>,
        environment_tool_grant_service: Arc<EnvironmentToolGrantService>,
        tool_release_service: Arc<ToolReleaseService>,
        environment_tool_middleware_grant_service: Arc<EnvironmentToolMiddlewareGrantService>,
        tool_middleware_release_service: Arc<ToolMiddlewareReleaseService>,
        native_tool_catalog: Arc<NativeToolCatalog>,
        mcp_import_resolver: Arc<McpImportResolver>,
        stream_limits: crate::config::DurableStreamRouteLimits,
        decisions: Decisions,
    ) -> DeploymentWriteService {
        Self {
            environment_service,
            deployment_repo,
            component_service,
            component_write_service,
            http_api_deployment_service,
            mcp_deployment_service,
            agent_secrets_service,
            registry_change_notifier,
            security_scheme_service,
            resource_definition_service,
            retry_policy_service,
            environment_tool_grant_service,
            tool_release_service,
            environment_tool_middleware_grant_service,
            tool_middleware_release_service,
            native_tool_catalog,
            mcp_import_resolver,
            stream_limits,
            decisions,
        }
    }

    pub async fn create_deployment(
        &self,
        environment_id: EnvironmentId,
        data: DeploymentCreation,
        auth: &AuthCtx,
    ) -> Result<CurrentDeployment, DeploymentWriteError> {
        let (http_routing_epoch, environment) =
            crate::services::capture_http_routing_epoch_before_snapshot(
                async {
                    self.deployment_repo
                        .get_http_routing_epoch_if_exists(environment_id.0)
                        .await
                        .map_err(DeploymentWriteError::from)
                },
                || async {
                    self.environment_service
                        .get(environment_id, false, auth)
                        .await
                        .map_err(|err| match err {
                            EnvironmentError::EnvironmentNotFound(environment_id) => {
                                DeploymentWriteError::ParentEnvironmentNotFound(environment_id)
                            }
                            other => other.into(),
                        })
                },
            )
            .await?;
        let http_routing_epoch = http_routing_epoch.ok_or(
            DeploymentWriteError::ParentEnvironmentNotFound(environment_id),
        )?;

        self.decisions
            .decide(
                auth,
                Operation::single(
                    CatalogOperation::DeployEnvironment,
                    Resource::None,
                    environment_target(
                        environment.owner_account_id,
                        environment.application_id,
                        environment.id,
                    ),
                ),
                environment_check(&environment, EnvironmentVerb::Deploy),
            )
            .await?;

        let mut data = data;

        let mut mcp_imports = data
            .mcp_imports
            .clone()
            .into_iter()
            .enumerate()
            .map(|(index, import)| {
                import
                    .into_parts(environment_id)
                    .map(|(import, credential)| (index as u32, import, credential))
                    .map_err(|reason| {
                        DeploymentWriteError::DeploymentValidationFailed(vec![
                            DeployValidationError::InvalidMcpImport {
                                index: index as u32,
                                reason,
                            },
                        ])
                    })
            })
            .collect::<Result<Vec<(u32, McpImport, Option<McpImportCredential>)>, _>>()?;

        if data.current_revision
            != environment
                .current_deployment
                .as_ref()
                .map(|cd| cd.revision)
        {
            return Err(DeploymentWriteError::ConcurrentDeployment);
        };

        let mut new_import_cards = HashMap::new();
        if mcp_imports
            .iter()
            .any(|(_, import, _)| import.initial_card.is_some())
        {
            let previous = match &environment.current_deployment {
                Some(current) => {
                    self.deployment_repo
                        .get_tool_deployment_state(
                            environment_id.0,
                            current.deployment_revision.into(),
                        )
                        .await?
                }
                None => None,
            };
            let previous_imports = previous
                .as_ref()
                .map(|state| {
                    state
                        .mcp_imports
                        .iter()
                        .map(|record| record.import_config.value().clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            for (index, import, _) in &mut mcp_imports {
                let new_card = prepare_mcp_import_initial_card(import, &previous_imports, auth)
                    .map_err(|reason| {
                        DeploymentWriteError::DeploymentValidationFailed(vec![
                            DeployValidationError::InvalidMcpImport {
                                index: *index,
                                reason,
                            },
                        ])
                    })?;
                if let Some(card) = new_card {
                    new_import_cards.insert(*index, card);
                }
            }
        }

        if data
            .remote_tools
            .iter()
            .any(|tool| !tool.configuration.provision.plugins.is_empty())
            || data
                .remote_tool_middlewares
                .iter()
                .any(|middleware| !middleware.provision.plugins.is_empty())
        {
            let previous = match environment
                .current_deployment
                .as_ref()
                .map(|d| d.deployment_revision)
            {
                Some(revision) => {
                    self.deployment_repo
                        .get_tool_deployment_state(environment_id.0, revision.into())
                        .await?
                }
                None => None,
            };
            for tool in &mut data.remote_tools {
                let prior = previous.as_ref().and_then(|state| {
                    state.registered_tools.iter().find(|record| {
                        !record.published
                            && record.tool_release_id.is_some()
                            && record.tool_name == tool.name.as_str()
                    })
                });
                self.prepare_remote_processor_installations(
                    &environment,
                    tool.name.as_str(),
                    &mut tool.configuration.provision.plugins,
                    prior
                        .map(|record| record.configuration.value().provision.plugins.as_slice())
                        .unwrap_or_default(),
                    auth,
                )
                .await?;
            }
            for middleware in &mut data.remote_tool_middlewares {
                let prior = previous
                    .as_ref()
                    .and_then(|state| state.middleware_snapshot.as_ref())
                    .and_then(|snapshot| {
                        snapshot
                            .registered_middlewares
                            .value()
                            .iter()
                            .find(|record| {
                                record.release_id.is_some()
                                    && record.definition.name == middleware.name.as_str()
                            })
                    });
                self.prepare_remote_processor_installations(
                    &environment,
                    middleware.name.as_str(),
                    &mut middleware.provision.plugins,
                    prior
                        .map(|record| record.provision.plugins.as_slice())
                        .unwrap_or_default(),
                    auth,
                )
                .await?;
            }
        }

        let deployment_hash_unchanged = environment
            .current_deployment
            .as_ref()
            .map(|ld| ld.deployment_hash)
            .is_some_and(|current_deployment_hash| {
                data.expected_deployment_hash == current_deployment_hash
            });

        let latest_deployment = self
            .get_latest_deployment_for_environment(&environment, &AuthCtx::System)
            .await?;

        let compatibility_check_enabled = environment.compatibility_check;

        let next_deployment_revision = latest_deployment
            .as_ref()
            .map(|ld| ld.revision.next())
            .transpose()?
            .unwrap_or(DeploymentRevision::INITIAL);

        tracing::info!("Creating deployment for environment: {environment_id}");

        let (
            components,
            http_api_deployments,
            mcp_deployments,
            agent_secrets_in_environment,
            resource_definitions_in_environment,
            retry_policies_in_environment,
        ) = tokio::try_join!(
            self.component_service
                .list_staged_components_for_environment(&environment, &AuthCtx::System)
                .map_err(DeploymentWriteError::from),
            self.http_api_deployment_service
                .list_staged_for_environment(&environment, &AuthCtx::System)
                .map_err(DeploymentWriteError::from),
            self.mcp_deployment_service
                .list_staged_for_environment(&environment, &AuthCtx::System)
                .map_err(DeploymentWriteError::from),
            self.agent_secrets_service
                .list_in_fetched_environment(&environment, &AuthCtx::System)
                .map_err(DeploymentWriteError::from),
            self.resource_definition_service
                .list_in_fetched_environment(&environment, &AuthCtx::System)
                .map_err(DeploymentWriteError::from),
            self.retry_policy_service
                .list_in_fetched_environment(&environment, &AuthCtx::System)
                .map_err(DeploymentWriteError::from),
        )?;

        tracing::info!(
            "Fetched staged deployment data for environment: {environment_id}, components: {}, http api deployments: {}, mcp deployments: {}, agent_secrets: {}, resource_definitions: {}, retry_policies: {}",
            components.len(),
            http_api_deployments.len(),
            mcp_deployments.len(),
            agent_secrets_in_environment.len(),
            resource_definitions_in_environment.len(),
            retry_policies_in_environment.len(),
        );

        let account_id = environment.owner_account_id;
        let mut remote_tool_names = BTreeSet::new();
        for deployment in &data.remote_tools {
            if !remote_tool_names.insert(deployment.name.clone()) {
                return Err(DeploymentWriteError::DuplicateRemoteToolName(
                    deployment.name.clone(),
                ));
            }
        }
        let remote_tool_references = data
            .remote_tools
            .iter()
            .map(|deployment| deployment.release.clone())
            .collect::<Vec<_>>();
        let resolved_remote_tools = self
            .environment_tool_grant_service
            .resolve_active_references_partial(&environment, &remote_tool_references, auth)
            .await?;
        let remote_tools = data
            .remote_tools
            .iter()
            .cloned()
            .zip(resolved_remote_tools)
            .collect::<Vec<_>>();
        let native_catalog = self.native_tool_catalog.active();
        for (declaration, resolved) in &remote_tools {
            let Some(resolved) = resolved else { continue };
            let release = &resolved.release;
            if !matches!(&release.source, ToolSource::Host { .. }) {
                continue;
            }
            let Some(native) = native_catalog.iter().find(|native| {
                native.release.source == release.source
                    && native.release.metadata_version == release.metadata_version
                    && native.release.metadata_digest == release.metadata_digest
            }) else {
                return Err(DeploymentWriteError::InvalidNativeToolDeclaration {
                    tool_name: declaration.name.clone(),
                    reason:
                        "the pinned host implementation and metadata are not in the server catalog"
                            .to_string(),
                });
            };
            let requested = &declaration.configuration.binding.config_keys_readable;
            if requested.intersection(&native.environment_binding.config_keys_readable)
                != *requested
            {
                return Err(DeploymentWriteError::InvalidNativeToolDeclaration {
                    tool_name: declaration.name.clone(),
                    reason:
                        "configKeysReadable exceeds the host implementation's readable config scope"
                            .to_string(),
                });
            }
        }
        let remote_middleware_references = data
            .remote_tool_middlewares
            .iter()
            .map(|deployment| deployment.release.clone())
            .collect::<Vec<_>>();
        let resolved_remote_middlewares = self
            .environment_tool_middleware_grant_service
            .resolve_active_references_partial(&environment, &remote_middleware_references, auth)
            .await?;
        let remote_middlewares = data
            .remote_tool_middlewares
            .iter()
            .cloned()
            .zip(resolved_remote_middlewares)
            .collect::<Vec<_>>();
        let mut deployment_context = DeploymentContext::new(
            environment,
            components,
            http_api_deployments,
            mcp_deployments,
        )?;
        // Only tool and middleware sources pin an executable revision.
        for component in deployment_context.components.values().filter(|component| {
            !component.metadata.tools().is_empty()
                || !component.metadata.tool_middlewares().is_empty()
        }) {
            let revision = self
                .component_service
                .executable_revision(component)
                .await?;
            deployment_context
                .executable_revisions
                .insert(component.id, revision);
        }

        let mut errors = Vec::new();
        let mut warnings: Vec<super::DeployValidationWarning> = Vec::new();

        deployment_context.validate_static_config(&mut errors);
        deployment_context.validate_agent_initial_files(&mut errors);

        if data.replace_incompatible_agent_secrets && compatibility_check_enabled {
            errors.push(DeployValidationError::ResetOverrideRequiresCompatibilityCheckDisabled);
        }

        // The routing epoch captured above makes the deployment fail if another deployment
        // changes these baselines before this one commits.
        let constructor_baselines = self
            .deployment_repo
            .list_agent_type_constructor_schemas(environment_id.0)
            .await?;
        for incompatibility in constructor_evolution_errors(
            constructor_baselines,
            deployment_context
                .registered_agent_types
                .values()
                .map(|registered| &registered.agent_type),
        ) {
            if compatibility_check_enabled {
                errors.push(DeployValidationError::IncompatibleConstructorChange {
                    agent_type: incompatibility.agent_type_name,
                    path: incompatibility.path,
                    reason: incompatibility.description,
                });
            } else {
                warnings.push(
                    super::DeployValidationWarning::IncompatibleConstructorChange(
                        golem_common::model::deployment::IncompatibleConstructorChange {
                            agent_type: incompatibility.agent_type_name,
                            path: incompatibility.path,
                            reason: incompatibility.description,
                        },
                    ),
                );
            }
        }

        let security_schemes_list = self
            .security_scheme_service
            .get_security_schemes_in_environment(environment_id, &AuthCtx::System)
            .await
            .map_err(anyhow::Error::new)?;

        let security_schemes_map: HashMap<
            SecuritySchemeName,
            golem_service_base::custom_api::SecuritySchemeDetails,
        > = security_schemes_list
            .into_iter()
            .map(|s| {
                let details = golem_service_base::custom_api::SecuritySchemeDetails {
                    id: s.id,
                    revision: s.revision,
                    name: s.name.clone(),
                    provider_type: s.provider_type,
                    client_id: s.client_id,
                    client_secret: s.client_secret,
                    redirect_url: s.redirect_url,
                    scopes: s.scopes,
                    login: s.login,
                };
                (s.name, details)
            })
            .collect();

        for (index, import, _) in &mcp_imports {
            if let Some(security_scheme) = &import.security_scheme
                && !security_schemes_map.contains_key(security_scheme)
            {
                errors.push(DeployValidationError::McpImportSecuritySchemeNotFound {
                    index: *index,
                    security_scheme: security_scheme.clone(),
                });
            }
        }

        let mut compiled_tools = deployment_context.compile_tools_with_remote(
            next_deployment_revision,
            &remote_tools,
            &mut errors,
            &mut warnings,
        );
        let mut registered_tool_middlewares = deployment_context
            .collect_tool_middleware_registrations(
                next_deployment_revision,
                &remote_middlewares,
                &mut errors,
            );
        let (mut environment_tool_bindings, agent_tool_binding_inputs) =
            deployment_context.tool_middleware_binding_inputs(&data.remote_tools);
        // Component and remote-tool hashes already cover their base bindings. Only explicit
        // middleware overrides belong in the deployment-level identity; the merged maps below
        // are used to compile the effective middleware chains.
        let registered_tool_names: BTreeSet<golem_common::model::tool::ToolName> = compiled_tools
            .registered_tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<BTreeSet<_>>();
        for (tool_name, binding) in &data.environment_tool_middleware_bindings {
            if registered_tool_names.contains(tool_name) {
                errors.push(DeployValidationError::ToolMiddleware {
                    middleware_name: None,
                    agent_type_name: None,
                    tool_name: Some(tool_name.clone()),
                    message: "dynamic middleware bindings can only target MCP tools".to_string(),
                });
                continue;
            }
            if environment_tool_bindings
                .insert(tool_name.clone(), binding.clone())
                .is_some()
            {
                errors.push(DeployValidationError::ToolMiddleware {
                    middleware_name: None,
                    agent_type_name: None,
                    tool_name: Some(tool_name.clone()),
                    message: "dynamic middleware binding duplicates a native tool binding"
                        .to_string(),
                });
            }
        }
        for (agent_type_name, bindings) in &data.agent_tool_middleware_bindings {
            for tool_name in bindings.keys() {
                errors.push(DeployValidationError::ToolMiddleware {
                    middleware_name: None,
                    agent_type_name: Some(agent_type_name.clone()),
                    tool_name: Some(tool_name.clone()),
                    message: "caller middleware cannot override a tool declaration; configure MCP middleware in the environment binding".into(),
                });
            }
        }
        let mut compiled_middleware = compile_tool_middleware_chains(
            next_deployment_revision,
            &compiled_tools.registered_tools,
            &compiled_tools.agent_tool_bindings,
            &registered_tool_middlewares,
            &data.universal_tool_middlewares,
            &environment_tool_bindings,
            &agent_tool_binding_inputs,
            &deployment_context
                .components
                .values()
                .map(|component| (component.id, component.component_name.clone()))
                .collect(),
            &deployment_context
                .components
                .values()
                .filter_map(|component| Some((component.id, component.package_metadata.as_ref()?)))
                .collect(),
            deployment_context.environment.tool_compatibility_mode,
        );
        for diagnostic in compiled_middleware.errors {
            let middleware_name = diagnostic
                .middleware_name
                .as_deref()
                .and_then(|name| name.try_into().ok());
            errors.push(DeployValidationError::ToolMiddleware {
                middleware_name,
                agent_type_name: diagnostic.agent_type_name,
                tool_name: diagnostic.tool_name,
                message: diagnostic.message,
            });
        }
        for diagnostic in compiled_middleware.warnings {
            warnings.push(super::DeployValidationWarning::ToolMiddleware(
                golem_common::model::deploy_validation_warning::ToolMiddlewareWarning {
                    middleware_name: diagnostic
                        .middleware_name
                        .as_deref()
                        .and_then(|name| name.try_into().ok()),
                    agent_type: diagnostic.agent_type_name,
                    tool_name: diagnostic.tool_name,
                    message: diagnostic.message,
                },
            ));
        }

        let mut compiled_routes = deployment_context.compile_http_api_routes(
            &compiled_middleware.declaration_chains,
            &security_schemes_map,
            &mut errors,
            &mut warnings,
            &self.stream_limits,
        );

        let compiled_mcps = deployment_context.compile_mcp_deployments(
            account_id,
            next_deployment_revision,
            &security_schemes_map,
            &compiled_tools,
            &compiled_middleware.declaration_chains,
            &mut errors,
        );

        let registered_tools_by_name = compiled_tools
            .registered_tools
            .iter()
            .map(|tool| (tool.name.clone(), tool.clone()))
            .collect();
        let mut tool_releases = self.tool_release_service.prepare_publications(
            &deployment_context.environment,
            &registered_tools_by_name,
            &data.publish_tools,
            auth,
        )?;
        let publications_need_change = self
            .tool_release_service
            .publications_need_change(&mut tool_releases)
            .await?;
        let registered_middlewares_by_name = registered_tool_middlewares
            .iter()
            .cloned()
            .map(|middleware| {
                (
                    middleware
                        .definition
                        .name
                        .as_str()
                        .try_into()
                        .expect("validated middleware name"),
                    middleware,
                )
            })
            .collect();
        let mut middleware_releases = self.tool_middleware_release_service.prepare_publications(
            &deployment_context.environment,
            &registered_middlewares_by_name,
            &data.publish_tool_middlewares,
            auth,
        )?;
        let middleware_publications_need_change = self
            .tool_middleware_release_service
            .publications_need_change(&mut middleware_releases)
            .await?;
        let middleware_release_ids = middleware_releases
            .iter()
            .map(|release| {
                (
                    release.tool_middleware_name.as_str(),
                    release.tool_middleware_release_id,
                )
            })
            .collect::<HashMap<_, _>>();
        for middleware in &mut registered_tool_middlewares {
            if let Some(id) = middleware_release_ids.get(middleware.definition.name.as_str()) {
                middleware.release_id = Some(
                    golem_common::model::tool_middleware_release::ToolMiddlewareReleaseId(*id),
                );
            }
        }
        for chain in compiled_middleware.declaration_chains.values_mut() {
            for occurrence in &mut chain.occurrences {
                if let Some(id) =
                    middleware_release_ids.get(occurrence.middleware.definition.name.as_str())
                {
                    occurrence.middleware.release_id = Some(
                        golem_common::model::tool_middleware_release::ToolMiddlewareReleaseId(*id),
                    );
                }
            }
        }
        let published_release_ids = tool_releases
            .iter()
            .map(|release| {
                (
                    release.tool_name.as_str(),
                    golem_common::model::tool_release::ToolReleaseId(release.tool_release_id),
                )
            })
            .collect::<HashMap<_, _>>();
        for tool in &mut compiled_tools.registered_tools {
            if let Some(release_id) = published_release_ids.get(tool.name.as_str()) {
                tool.release_id = Some(*release_id);
            }
        }
        for binding in &mut compiled_tools.agent_tool_bindings {
            if let Some(release_id) = published_release_ids.get(binding.tool_name.as_str()) {
                binding.release_id = Some(*release_id);
            }
        }

        let previous_registered_tools = match &deployment_context.environment.current_deployment {
            Some(current)
                if compiled_tools
                    .registered_tools
                    .iter()
                    .any(|tool| tool.configuration.initial_permissions != Default::default()) =>
            {
                self.deployment_repo
                    .get_tool_deployment_state(environment_id.0, current.deployment_revision.into())
                    .await?
                    .map(|state| state.registered_tools)
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        let new_tool_initial_cards = prepare_declaration_initial_cards(
            &mut compiled_tools.registered_tools,
            &previous_registered_tools,
            auth,
        )
        .map_err(DeploymentWriteError::DeploymentValidationFailed)?;

        let (new_agent_secrets, updated_agent_secrets, replaced_agent_secrets) = deployment_context
            .deployment_agent_secret_creations_and_updates(
                agent_secrets_in_environment,
                data.agent_secret_defaults,
                data.replace_incompatible_agent_secrets,
                &mut errors,
            );

        let new_resource_definitions = deployment_context.deployment_resource_definition_creations(
            resource_definitions_in_environment,
            data.quota_resource_defaults,
            &mut errors,
        );

        let new_retry_policies = deployment_context.deployment_retry_policy_creations(
            retry_policies_in_environment,
            data.retry_policy_defaults,
            auth.actor_account_id(),
            &mut errors,
        )?;

        if !errors.is_empty() {
            return Err(DeploymentWriteError::DeploymentValidationFailed(errors));
        }

        let actual_hash = deployment_context
            .hash_with_tools(
                &compiled_tools,
                &data.publish_tools,
                &mcp_imports
                    .iter()
                    .map(|(_, import, _)| import.clone())
                    .collect::<Vec<_>>(),
                &registered_tool_middlewares,
                &data.publish_tool_middlewares,
                &data.universal_tool_middlewares,
                deployment_context.environment.tool_compatibility_mode,
                &environment_tool_bindings,
                &agent_tool_binding_inputs,
                &data.environment_tool_middleware_bindings,
                &data.agent_tool_middleware_bindings,
            )
            .map_err(anyhow::Error::new)?;
        if data.expected_deployment_hash != actual_hash {
            return Err(DeploymentWriteError::DeploymentHashMismatch {
                requested_hash: data.expected_deployment_hash,
                actual_hash,
            });
        }

        if deployment_hash_unchanged
            && new_agent_secrets.is_empty()
            && updated_agent_secrets.is_empty()
            && replaced_agent_secrets.is_empty()
            && new_resource_definitions.is_empty()
            && new_retry_policies.is_empty()
            && !publications_need_change
            && !middleware_publications_need_change
        {
            return Err(DeploymentWriteError::NoOpDeployment);
        }

        prepare_router_file_indexes(&deployment_context, &mut compiled_routes)?;
        let registered_tool_names = compiled_tools
            .registered_tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        // The name of a default tool is reserved: an MCP import must not supply a tool with a
        // name that a default tool has, when the deployment has a tool with that name. That
        // tool can be a tool of the application or a native tool of this server. When the
        // tools of the imports cannot be read now, an import that can supply such a name by
        // its prefix and filters is refused too: nothing shows that it does not supply it.
        let reserved_tool_names = registered_tool_names
            .iter()
            .filter(|name| DEFAULT_TOOLS.iter().any(|tool| tool.name == name.as_str()))
            .cloned()
            .collect::<BTreeSet<_>>();
        let mcp_import_discovery = self
            .mcp_import_resolver
            .deployment_discovery(
                environment_id,
                data.mcp_imports,
                registered_tool_names,
                &reserved_tool_names,
                auth.clone(),
            )
            .await;
        let reserved_name_errors = mcp_import_discovery
            .reserved_name_conflicts
            .into_iter()
            .map(
                |(index, tool_name)| DeployValidationError::McpImportToolHasDefaultToolName {
                    index,
                    tool_name,
                },
            )
            .chain(
                mcp_import_discovery
                    .unread_reserved_names
                    .into_iter()
                    .map(
                        |unread| DeployValidationError::McpImportNotReadWithDefaultToolName {
                            index: unread.import_index,
                            tool_name: unread.tool_name,
                            reason: unread.reason,
                        },
                    ),
            )
            .collect::<Vec<_>>();
        if !reserved_name_errors.is_empty() {
            return Err(DeploymentWriteError::DeploymentValidationFailed(
                reserved_name_errors,
            ));
        }
        warnings.extend(mcp_import_discovery.warnings);

        let mut record = DeploymentRevisionCreationRecord::from_model(
            environment_id,
            next_deployment_revision,
            data.version,
            data.expected_deployment_hash,
            deployment_context.components.into_values().collect(),
            deployment_context
                .http_api_deployments
                .into_values()
                .collect(),
            deployment_context.mcp_deployments.into_values().collect(),
            compiled_routes,
            compiled_mcps,
            deployment_context
                .registered_agent_types
                .into_values()
                .map(PreparedAgentType::from)
                .collect(),
            compiled_tools,
            mcp_imports,
            tool_releases,
            crate::repo::model::deployment::DeploymentMiddlewareCreationInput {
                registered: registered_tool_middlewares,
                declaration_chains: compiled_middleware.declaration_chains,
                releases: middleware_releases,
                universal: data.universal_tool_middlewares,
                compatibility_mode: deployment_context.environment.tool_compatibility_mode,
                published: data.publish_tool_middlewares,
                remote: data
                    .remote_tool_middlewares
                    .into_iter()
                    .map(|middleware| middleware.name)
                    .collect(),
                environment_bindings: environment_tool_bindings,
                agent_bindings: agent_tool_binding_inputs,
            },
            new_agent_secrets,
            updated_agent_secrets,
            replaced_agent_secrets,
            new_resource_definitions,
            new_retry_policies,
            auth.actor_account_id(),
        )?;

        for import in &mut record.mcp_imports {
            import.new_initial_card =
                new_import_cards.remove(&(import.deployment.import_index as u32));
        }
        record.new_tool_initial_cards = new_tool_initial_cards;

        let ext_revision = self
            .deployment_repo
            .deploy(
                record,
                deployment_context.environment.version_check,
                http_routing_epoch,
            )
            .await
            .map_err(|err| match err {
                DeployRepoError::AgentSecretConflict { path } => {
                    tracing::warn!(
                        "Failing deployment due to secret conflict for path {}",
                        path.join(".")
                    );
                    DeploymentWriteError::ConcurrentDeployment
                }
                DeployRepoError::RetryPolicyConflict { name } => {
                    tracing::warn!(
                        "Failing deployment due to retry policy conflict for name {}",
                        name
                    );
                    DeploymentWriteError::ConcurrentDeployment
                }
                DeployRepoError::ConcurrentModification => {
                    DeploymentWriteError::ConcurrentDeployment
                }
                DeployRepoError::TypeIdSpaceExhausted => DeploymentWriteError::TypeIdSpaceExhausted,
                DeployRepoError::VersionAlreadyExists { version } => {
                    DeploymentWriteError::VersionAlreadyExists { version }
                }
                DeployRepoError::ToolReleaseImmutableConflict => {
                    DeploymentWriteError::ToolReleaseImmutableConflict
                }
                DeployRepoError::ToolReleaseDePublishedConflict => {
                    DeploymentWriteError::ToolReleaseDePublishedConflict
                }
                DeployRepoError::ToolMiddlewareReleaseImmutableConflict => {
                    DeploymentWriteError::ToolMiddlewareReleaseImmutableConflict
                }
                DeployRepoError::ToolMiddlewareReleaseDePublishedConflict => {
                    DeploymentWriteError::ToolMiddlewareReleaseDePublishedConflict
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier);

        let mut deployment: CurrentDeployment = ext_revision.try_into()?;
        deployment.validation_warnings = warnings;

        for warning in &deployment.validation_warnings {
            if let super::DeployValidationWarning::McpImportDiscovery(warning) = warning {
                tracing::warn!(
                    environment_id = %environment_id,
                    deployment_revision = %deployment.revision,
                    import_index = ?warning.import_index,
                    upstream_tool_name = ?warning.upstream_tool_name,
                    reason = %warning.reason,
                    "MCP import deployment discovery warning"
                );
            }
        }

        Ok(deployment)
    }

    pub async fn rollback_environment(
        &self,
        environment_id: EnvironmentId,
        payload: DeploymentRollback,
        auth: &AuthCtx,
    ) -> Result<CurrentDeployment, DeploymentWriteError> {
        let (http_routing_epoch, environment) =
            crate::services::capture_http_routing_epoch_before_snapshot(
                async {
                    self.deployment_repo
                        .get_http_routing_epoch_if_exists(environment_id.0)
                        .await
                        .map_err(DeploymentWriteError::from)
                },
                || async {
                    self.environment_service
                        .get(environment_id, false, auth)
                        .await
                        .map_err(|err| match err {
                            EnvironmentError::EnvironmentNotFound(environment_id) => {
                                DeploymentWriteError::ParentEnvironmentNotFound(environment_id)
                            }
                            other => other.into(),
                        })
                },
            )
            .await?;
        let http_routing_epoch = http_routing_epoch.ok_or(
            DeploymentWriteError::ParentEnvironmentNotFound(environment_id),
        )?;

        authorize_environment_permission(auth, &environment, EnvironmentVerb::Deploy)?;

        let current_deployment = environment
            .current_deployment
            .ok_or(DeploymentWriteError::EnvironmentNotYetDeployed)?;

        if payload.current_revision != current_deployment.revision {
            return Err(DeploymentWriteError::ConcurrentDeployment);
        }

        if current_deployment.deployment_revision == payload.deployment_revision {
            // environment is already at target version, nothing to do
            return Err(DeploymentWriteError::NoOpDeployment);
        }

        let target_deployment: Deployment = self
            .deployment_repo
            .get_deployment_revision(environment_id.0, payload.deployment_revision.into())
            .await?
            .ok_or(DeploymentWriteError::DeploymentNotFound(
                payload.deployment_revision,
            ))?
            .try_into()?;

        self.validate_deployment_http_routes(environment_id, payload.deployment_revision)
            .await?;

        let revision_record = self
            .deployment_repo
            .set_current_deployment(
                auth.actor_account_id().0,
                environment_id.0,
                payload.deployment_revision.into(),
                http_routing_epoch,
            )
            .await
            .map_err(|e| match e {
                DeployRepoError::ConcurrentModification => {
                    DeploymentWriteError::ConcurrentDeployment
                }
                other => other.into(),
            })?
            .signal_new_events_available(&self.registry_change_notifier);

        let current_deployment: CurrentDeployment = revision_record
            .into_model(target_deployment.version, target_deployment.deployment_hash)?;

        Ok(current_deployment)
    }

    async fn validate_deployment_http_routes(
        &self,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
    ) -> Result<(), DeploymentWriteError> {
        use super::validate_final_http_api_router_for_origin;
        use crate::model::api_definition::BoundCompiledRoute;
        use golem_common::model::domain_registration::Domain;
        use golem_service_base::custom_api::RouteBehaviour;

        let mut errors = Vec::new();
        for domain in self
            .deployment_repo
            .list_domains_for_deployment(environment_id.0, deployment_revision.into())
            .await?
        {
            let bound_routes = self
                .deployment_repo
                .list_compiled_routes_for_domain_and_deployment(
                    environment_id.0,
                    deployment_revision.into(),
                    &domain,
                )
                .await?
                .into_iter()
                .map(BoundCompiledRoute::try_from)
                .collect::<Result<Vec<_>, _>>()?;
            let mut schemes = HashMap::new();
            let routes = bound_routes
                .into_iter()
                .map(|bound| {
                    if bound.security_scheme_missing {
                        errors.push(DeployValidationError::HttpApiDeploymentInvalidRoute {
                            domain: Domain(domain.clone()),
                            path: bound.route.path.clone(),
                            error: "route references a missing security scheme".into(),
                        });
                    }
                    if let Some(details) = bound.security_scheme {
                        schemes.insert(details.name.clone(), details);
                    }
                    bound.route
                })
                .collect::<Vec<_>>();
            let Some(public_origin) = routes.iter().find_map(|route| match &route.behaviour {
                RouteBehaviour::OpenApiSpec(behavior) => {
                    Some(behavior.scheme.origin(&Domain(domain.clone())))
                }
                _ => None,
            }) else {
                return Err(anyhow::anyhow!(
                    "Deployment HTTP routes for {domain} have no OpenAPI route"
                )
                .into());
            };
            validate_final_http_api_router_for_origin(
                &Domain(domain),
                &public_origin,
                &routes,
                &schemes,
                &mut errors,
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(DeploymentWriteError::DeploymentValidationFailed(errors))
        }
    }

    async fn get_latest_deployment_for_environment(
        &self,
        environment: &Environment,
        auth: &AuthCtx,
    ) -> Result<Option<Deployment>, DeploymentWriteError> {
        authorize_environment_permission(auth, environment, EnvironmentVerb::ViewDeployment)?;

        let deployment: Option<Deployment> = self
            .deployment_repo
            .get_latest_revision(environment.id.0)
            .await?
            .map(|r| r.try_into())
            .transpose()?;

        Ok(deployment)
    }

    async fn prepare_remote_processor_installations(
        &self,
        environment: &Environment,
        owner: &str,
        plugins: &mut [InstalledPlugin],
        previous: &[InstalledPlugin],
        auth: &AuthCtx,
    ) -> Result<(), DeploymentWriteError> {
        assign_remote_installations(owner, plugins, previous, auth.access_account_id())?;
        self.component_write_service
            .validate_remote_processor_installations(environment, plugins, previous, auth)
            .await
            .map_err(|error| match error {
                ComponentError::InternalError(error) => DeploymentWriteError::InternalError(error),
                ComponentError::Unauthorized(error) => DeploymentWriteError::Unauthorized(error),
                error => DeploymentWriteError::InvalidProcessorInstallations {
                    owner: owner.to_string(),
                    reason: error.to_safe_string(),
                },
            })
    }
}

fn prepare_mcp_import_initial_card(
    import: &mut McpImport,
    previous: &[McpImport],
    auth: &AuthCtx,
) -> Result<Option<CardRecord>, String> {
    let Some(permissions) = &import.initial_card else {
        return Ok(None);
    };
    if let Some(prior) = previous
        .iter()
        .find(|prior| prior.authored() == import.authored())
    {
        prior.validate_initial_card()?;
        import.issued_initial_card = prior.issued_initial_card.clone();
        return Ok(None);
    }

    let record = mint_initial_card(
        permissions,
        auth,
        "create MCP import initial permission card",
    )?;
    import.issued_initial_card = Some(
        record
            .clone()
            .try_into()
            .map_err(|error: RepoError| error.to_safe_string())?,
    );
    Ok(Some(record))
}

/// Builds an initial card from authored permissions within the deployer's delegation. A system
/// deployment has no delegation surface and mints the authored bounds as they are.
fn mint_initial_card(
    permissions: &golem_common::model::component::AgentTypeInitialPermissions,
    auth: &AuthCtx,
    action: &str,
) -> Result<CardRecord, String> {
    let card = if matches!(auth, AuthCtx::System) {
        let card = permissions.to_polymorphic_card();
        crate::services::card::check_new_card_path_limit(&card)?;
        golem_common::model::card::permission_card_envelope(
            &card.lower_positive,
            &card.lower_negative,
            &card.upper_positive,
            &card.upper_negative,
        )?;
        card
    } else {
        let surface = auth
            .delegation_surface_for_card_derivation(action)
            .map_err(|error| error.to_safe_string())?;
        prepare_initial_card_for_minting(permissions, surface)?
    };
    Ok(CardRecord::polymorphic_creation(card, None))
}

/// Gives each declaration that grants initial permissions its initial card. A declaration whose
/// authored permissions match the previous deployment's declaration of the same name keeps that
/// declaration's card; any other declaration gets a new card within the deployer's delegation.
/// Returns the new cards by tool name.
fn prepare_declaration_initial_cards(
    tools: &mut [golem_common::model::tool::ToolRegistration],
    previous: &[crate::repo::model::deployment::DeploymentRegisteredToolRecord],
    auth: &AuthCtx,
) -> Result<std::collections::BTreeMap<String, CardRecord>, Vec<DeployValidationError>> {
    let mut new_cards = std::collections::BTreeMap::new();
    let mut errors = Vec::new();
    for tool in tools {
        let permissions = &tool.configuration.initial_permissions;
        if *permissions == Default::default() {
            tool.initial_card = None;
            continue;
        }
        if let Some(prior) = previous.iter().find(|prior| {
            prior.tool_name == tool.name.as_str()
                && prior.configuration.value().initial_permissions == *permissions
                && prior.initial_card.is_some()
        }) {
            tool.initial_card = prior.initial_card.as_ref().map(|card| card.value().clone());
            continue;
        }
        let issued = mint_initial_card(
            permissions,
            auth,
            "create tool declaration initial permission card",
        )
        .and_then(|record| {
            let card = record
                .clone()
                .try_into()
                .map_err(|error: RepoError| error.to_safe_string())?;
            Ok((record, card))
        });
        match issued {
            Ok((record, card)) => {
                tool.initial_card = Some(card);
                new_cards.insert(tool.name.to_string(), record);
            }
            Err(reason) => errors.push(DeployValidationError::InvalidToolInitialPermissions {
                tool_name: tool.name.clone(),
                reason,
            }),
        }
    }
    if errors.is_empty() {
        Ok(new_cards)
    } else {
        Err(errors)
    }
}

fn assign_remote_installations(
    owner: &str,
    plugins: &mut [InstalledPlugin],
    previous: &[InstalledPlugin],
    installer: AccountId,
) -> Result<(), DeploymentWriteError> {
    let mut names = BTreeSet::new();
    let mut priorities = BTreeSet::new();
    for plugin in plugins.iter_mut() {
        let reason = if plugin.installation_name.trim().is_empty() {
            Some("Installation name must not be blank".to_string())
        } else if !names.insert(plugin.installation_name.clone()) {
            Some(format!(
                "Duplicate installation name {:?}",
                plugin.installation_name
            ))
        } else if !priorities.insert(plugin.priority) {
            Some(format!(
                "Duplicate installation priority {}",
                plugin.priority.0
            ))
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(DeploymentWriteError::InvalidProcessorInstallations {
                owner: owner.to_string(),
                reason,
            });
        }
        if let Some(prior) = previous.iter().find(|prior| {
            prior.installation_name == plugin.installation_name && prior.has_same_source(plugin)
        }) {
            plugin.installation_id = prior.installation_id;
            // An update preserves the original installer, as for a component installation.
            plugin.installed_by = prior.installed_by;
        } else {
            plugin.installation_id = PluginInstallationId::new();
            plugin.installed_by = installer;
        }
    }
    Ok(())
}

/// Compares each deployed agent type's constructor with the last deployed constructor of
/// its name, ordered by agent type name. Names without a baseline are new and pass.
fn constructor_evolution_errors<'a>(
    baselines: Vec<(String, Blob<SchemaGraph>)>,
    agent_types: impl IntoIterator<Item = &'a AgentTypeSchema>,
) -> Vec<SchemaEvolutionError> {
    let baselines: HashMap<String, SchemaGraph> = baselines
        .into_iter()
        .map(|(name, schema)| (name, schema.into_value()))
        .collect();
    let mut agent_types: Vec<&AgentTypeSchema> = agent_types.into_iter().collect();
    agent_types.sort_by(|a, b| a.type_name.cmp(&b.type_name));
    agent_types
        .into_iter()
        .filter_map(|agent_type| {
            baselines
                .get(&agent_type.type_name.0)
                .map(|baseline| (agent_type, baseline))
        })
        .flat_map(|(agent_type, baseline)| {
            validate_constructor_evolution(
                &agent_type.type_name,
                baseline,
                &constructor_key_schema(agent_type),
            )
        })
        .collect()
}

#[cfg(test)]
mod remote_installation_tests {
    use super::*;
    use golem_common::model::component::{ComponentId, ComponentRevision, PluginPriority};
    use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId;
    use golem_common::model::plugin_registration::PluginRegistrationId;
    use test_r::test;

    #[test]
    fn remote_installation_identity_survives_parameter_changes_but_not_grant_changes() {
        let old = InstalledPlugin {
            installation_id: PluginInstallationId::new(),
            installation_name: "audit".to_string(),
            environment_plugin_grant_id: Some(EnvironmentPluginGrantId::new()),
            priority: PluginPriority(0),
            parameters: Default::default(),
            plugin_registration_id: Some(PluginRegistrationId::new()),
            plugin_name: "exporter".to_string(),
            plugin_version: "1".to_string(),
            oplog_processor_component_id: None,
            oplog_processor_component_revision: None,
            installed_by: AccountId::new(),
        };
        let mut current = old.clone();
        let deployer = AccountId::new();
        current.installation_id = PluginInstallationId::new();
        current
            .parameters
            .insert("destination".into(), "new".into());
        assign_remote_installations(
            "remote",
            std::slice::from_mut(&mut current),
            std::slice::from_ref(&old),
            deployer,
        )
        .unwrap();
        assert_eq!(current.installation_id, old.installation_id);
        assert_eq!(current.installed_by, old.installed_by);
        assert_eq!(current.parameters["destination"], "new");

        current.environment_plugin_grant_id = Some(EnvironmentPluginGrantId::new());
        assign_remote_installations(
            "remote",
            std::slice::from_mut(&mut current),
            std::slice::from_ref(&old),
            deployer,
        )
        .unwrap();
        assert_ne!(current.installation_id, old.installation_id);
        assert_eq!(current.installed_by, deployer);

        current.installation_name = " \t".to_string();
        assert!(matches!(
            assign_remote_installations(
                "remote",
                std::slice::from_mut(&mut current),
                &[],
                deployer
            ),
            Err(DeploymentWriteError::InvalidProcessorInstallations { .. })
        ));
    }

    #[test]
    fn remote_component_installation_identity_does_not_span_two_processor_revisions() {
        let processor = ComponentId::new();
        let old = InstalledPlugin {
            installation_id: PluginInstallationId::new(),
            installation_name: "audit".to_string(),
            environment_plugin_grant_id: None,
            priority: PluginPriority(0),
            parameters: Default::default(),
            plugin_registration_id: None,
            plugin_name: "processor".to_string(),
            plugin_version: "hash".to_string(),
            oplog_processor_component_id: Some(processor),
            oplog_processor_component_revision: Some(ComponentRevision::INITIAL),
            installed_by: AccountId::new(),
        };
        let deployer = AccountId::new();

        let mut same_revision = old.clone();
        same_revision.installation_id = PluginInstallationId::new();
        assign_remote_installations(
            "remote",
            std::slice::from_mut(&mut same_revision),
            std::slice::from_ref(&old),
            deployer,
        )
        .unwrap();
        assert_eq!(same_revision.installation_id, old.installation_id);

        let mut next_revision = old.clone();
        next_revision.installation_id = PluginInstallationId::new();
        next_revision.oplog_processor_component_revision =
            Some(ComponentRevision::INITIAL.next().unwrap());
        assign_remote_installations(
            "remote",
            std::slice::from_mut(&mut next_revision),
            std::slice::from_ref(&old),
            deployer,
        )
        .unwrap();
        assert_ne!(next_revision.installation_id, old.installation_id);
        assert_eq!(next_revision.installed_by, deployer);
    }
}

#[cfg(test)]
mod initial_card_tests {
    use super::*;
    use golem_common::model::card::parse_polymorphic_permission;
    use golem_common::model::component::AgentTypeInitialPermissions;
    use test_r::test;

    fn permissions_with_path(segments: usize) -> AgentTypeInitialPermissions {
        let grant = parse_polymorphic_permission(&format!(
            "filesystem(?agent) @ * : read : {}",
            "/a".repeat(segments)
        ))
        .unwrap();
        AgentTypeInitialPermissions::from_patterns(vec![grant], Vec::new(), Vec::new(), Vec::new())
    }

    #[test]
    fn a_system_deployment_refuses_a_path_longer_than_a_permission_card_allows() {
        let action = "create tool declaration initial permission card";
        assert!(mint_initial_card(&permissions_with_path(256), &AuthCtx::System, action).is_ok());
        let error =
            mint_initial_card(&permissions_with_path(257), &AuthCtx::System, action).unwrap_err();
        assert!(
            error.contains(
                "the path pattern has 257 segments; a permission card allows at most 256"
            ),
            "{error}"
        );
    }
}

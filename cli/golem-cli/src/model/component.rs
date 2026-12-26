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

use crate::agent_id_display::SourceLanguage;
use crate::agent_id_display::render_type_for_language;
use crate::log::LogColorize;
use crate::model::app::{
    AgentLayerProperties, ComponentLayerId, ComponentLayerProperties, InitialComponentFile,
};
use crate::model::app_raw;
use crate::model::cli_output::StructuredOutput;
use crate::model::config::StaticConfigFieldView;
use crate::model::environment::ResolvedEnvironmentIdentity;
use crate::model::language::GuestLanguage;
use crate::model::masking::{
    Masked, MaskingConfig, is_sensitive_key, mask_config_bindings, mask_json_leaf_values,
    mask_plugin_installation_parameters, mask_secret, mask_sensitive_map,
};
use crate::model::text_format::*;
use anyhow::bail;
use colored::Colorize;
use colored::control::SHOULD_COLORIZE;
use golem_common::base_model::component_metadata::{
    AgentTypeProvisionConfig, ConfigBinding, ConfigBindingSource, OplogProcessorConfigDeclaration,
};
use golem_common::model::AgentId;
use golem_common::model::agent::{AgentConfigSource, AgentFileContentHash, AgentTypeName};
use golem_common::model::card::owner::{AgentOwnerLeaf, AgentOwnerLeafPattern, AgentOwnerPattern};
use golem_common::model::card::recipient::{
    RecipientMonomorphizationContext, RecipientOwnerContext, RecipientPattern,
};
use golem_common::model::card::{
    AgentPermissionMonomorphizationContext, ClassPermissionTarget, EnvResourcePattern, EnvVarName,
    EnvVerb, PermissionTarget, PolymorphicCard, PolymorphicManifestPermissionPattern, StoredCard,
    agent_effective_surface_from_wallet, parse_polymorphic_manifest_permission_grant,
    parse_polymorphic_permission,
};
use golem_common::model::component::{
    AgentFileOptions, AgentFilePath, AgentTypeInitialPermissions, AgentTypeProvisionConfigCreation,
    ArchiveFilePath, PluginInstallation,
};
use golem_common::model::component::{AgentFilePermissions, ComponentName};
use golem_common::model::component::{
    ComponentDto, ComponentId, ComponentRevision, ConfigBindingDto,
};
use golem_common::model::component::{InitialAgentFile, InstalledPlugin};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::tool::{ToolDeploymentMetadata, ToolName, ToolProvisionConfig};
use golem_common::model::tool_middleware::{ToolMiddlewareDeploymentMetadata, ToolMiddlewareName};
use golem_common::model::{diff, tool};
use golem_common::schema::agent::{AgentTypeKind, AgentTypeSchema, InputSchema, OutputSchema};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::tool::Tool;
use heck::{ToLowerCamelCase, ToSnakeCase};
use itertools::Itertools;
use jiff::Timestamp;
use serde::Serializer;
use serde::ser::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedInitialPermissionCard {
    pub lower_positive: Vec<PolymorphicManifestPermissionPattern>,
    pub lower_negative: Vec<PolymorphicManifestPermissionPattern>,
    pub upper_positive: Vec<PolymorphicManifestPermissionPattern>,
    pub upper_negative: Vec<PolymorphicManifestPermissionPattern>,
}

impl ParsedInitialPermissionCard {
    pub fn from_grant_strings(
        lower_positive: Vec<String>,
        lower_negative: Vec<String>,
        upper_positive: Vec<String>,
        upper_negative: Vec<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            lower_positive: parse_manifest_grants(lower_positive)?,
            lower_negative: parse_manifest_grants(lower_negative)?,
            upper_positive: parse_manifest_grants(upper_positive)?,
            upper_negative: parse_manifest_grants(upper_negative)?,
        })
    }

    pub fn resolve_recipients(
        self,
        context: &RecipientMonomorphizationContext,
    ) -> AgentTypeInitialPermissions {
        AgentTypeInitialPermissions::from_patterns(
            self.lower_positive
                .into_iter()
                .map(|grant| grant.monomorphize_recipient(context))
                .collect(),
            self.lower_negative
                .into_iter()
                .map(|grant| grant.monomorphize_recipient(context))
                .collect(),
            self.upper_positive
                .into_iter()
                .map(|grant| grant.monomorphize_recipient(context))
                .collect(),
            self.upper_negative
                .into_iter()
                .map(|grant| grant.monomorphize_recipient(context))
                .collect(),
        )
    }
}

fn parse_manifest_grants(
    grants: Vec<String>,
) -> anyhow::Result<Vec<PolymorphicManifestPermissionPattern>> {
    grants
        .into_iter()
        .map(|grant| {
            let patterns = parse_polymorphic_manifest_permission_grant(&grant)
                .map_err(|err| anyhow::anyhow!("invalid grant '{}': {}", grant, err))?;
            for pattern in &patterns {
                pattern.check_path_segment_limit().map_err(|err| {
                    anyhow::anyhow!("invalid grant '{}': {}", grant_start(&grant), err)
                })?;
            }
            Ok(patterns)
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .map(|grants| grants.into_iter().flatten().collect())
}

/// The start of a grant, for an error about a path that can be very long.
fn grant_start(grant: &str) -> String {
    const SHOWN_CHARS: usize = 100;
    match grant.char_indices().nth(SHOWN_CHARS) {
        Some((end, _)) => format!("{}...", &grant[..end]),
        None => grant.to_string(),
    }
}

pub enum ComponentRevisionSelection {
    /// The component revision of the agent with this ID in the environment.
    ByAgentId(EnvironmentId, AgentId),
    ByExplicitRevision(ComponentRevision),
}

impl From<ComponentRevision> for ComponentRevisionSelection {
    fn from(value: ComponentRevision) -> Self {
        Self::ByExplicitRevision(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentNameMatchKind {
    AppCurrentDir,
    App,
    Unknown,
}

pub struct SelectedComponents {
    pub environment: ResolvedEnvironmentIdentity,
    pub component_names: Vec<ComponentName>,
}

pub enum ComponentUpsertResult {
    Skipped,
    Added(ComponentDto),
    Updated(ComponentDto),
}

impl ComponentUpsertResult {
    pub fn into_component(self) -> Option<ComponentDto> {
        match self {
            ComponentUpsertResult::Skipped => None,
            ComponentUpsertResult::Added(component) => Some(component),
            ComponentUpsertResult::Updated(component) => Some(component),
        }
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentView {
    pub component_name: ComponentName,
    pub component_id: ComponentId,
    pub component_revision: u64,
    pub component_size: u64,
    pub created_at: Timestamp,
    pub environment_id: EnvironmentId,
    pub exports: Vec<String>,
    pub agent_types: Vec<AgentTypeSchema>,
    pub oplog_processor_config: Option<OplogProcessorConfigDeclaration>,
    pub agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
    pub tools: BTreeMap<ToolName, ToolDeploymentMetadata>,
    pub tool_middlewares: BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>,
    pub files: Vec<InitialAgentFile>,
}

impl Masked for ComponentView {
    fn masked(mut self, config: MaskingConfig) -> anyhow::Result<Self> {
        if config.show_secrets {
            return Ok(self);
        }

        let secret_config_paths_by_agent_type = self
            .agent_types
            .iter()
            .map(|agent_type| {
                (
                    agent_type.type_name.0.clone(),
                    agent_type
                        .config
                        .iter()
                        .filter(|config| config.source == AgentConfigSource::Secret)
                        .map(|config| config.path.join("."))
                        .collect::<BTreeSet<_>>(),
                )
            })
            .collect::<BTreeMap<_, _>>();

        for (agent_type_name, provision_config) in &mut self.agent_type_provision_configs {
            provision_config.env = mask_sensitive_map(config, &provision_config.env);

            for plugin in &mut provision_config.plugins {
                mask_plugin_installation_parameters(config, &mut plugin.parameters, |_| {
                    mask_secret()
                });
            }

            if let Some(secret_paths) = secret_config_paths_by_agent_type.get(&agent_type_name.0) {
                mask_config_bindings(config, &mut provision_config.config, secret_paths);
            }
        }

        for provision in self
            .tools
            .values_mut()
            .map(|tool| &mut tool.configuration.provision)
            .chain(
                self.tool_middlewares
                    .values_mut()
                    .map(|middleware| &mut middleware.provision),
            )
        {
            mask_json_leaf_values(&mut provision.config.0);
            provision.env = mask_sensitive_map(config, &provision.env);
            for plugin in &mut provision.plugins {
                mask_plugin_installation_parameters(config, &mut plugin.parameters, |_| {
                    mask_secret()
                });
            }
        }

        Ok(self)
    }
}

impl ComponentView {
    pub fn new(value: ComponentDto) -> Self {
        let metadata: golem_common::model::component_metadata::ComponentMetadata =
            value.metadata.into();
        let agent_types = metadata.agent_types().to_vec();
        let exports = { show_exported_agents(&agent_types, true, true) };

        ComponentView {
            component_name: value.component_name,
            component_id: value.id,
            component_revision: value.revision.into(),
            component_size: value.component_size,
            created_at: value.created_at,
            environment_id: value.environment_id,
            exports,
            agent_types,
            oplog_processor_config: metadata.oplog_processor_config().cloned(),
            agent_type_provision_configs: metadata.agent_type_provision_configs().clone(),
            tools: metadata.tools().clone(),
            tool_middlewares: metadata.tool_middlewares().clone(),
            files: metadata.component_provision_config().files.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AgentTypeManifestProvisionConfig {
    pub env: BTreeMap<String, String>,
    pub config: Vec<ConfigBindingDto>,
    pub initial_card: Option<ParsedInitialPermissionCard>,
    pub files: Vec<crate::model::app::ProvisionFile>,
    pub plugins: Vec<app_raw::PluginInstallation>,
}

impl AgentTypeManifestProvisionConfig {
    pub fn to_provision_config_creation(
        &self,
        resolved_plugins: Vec<PluginInstallation>,
        initial_permissions: AgentTypeInitialPermissions,
    ) -> anyhow::Result<AgentTypeProvisionConfigCreation> {
        let files = self
            .files
            .iter()
            .map(|file| &file.file)
            .map(|f| {
                let archive_path = ArchiveFilePath(f.target_path.clone());
                let options = AgentFileOptions {
                    target_path: AgentFilePath(f.target_path.clone()),
                    permissions: f.permissions.unwrap_or(AgentFilePermissions::ReadOnly),
                };
                (archive_path, options)
            })
            .collect();
        Ok(AgentTypeProvisionConfigCreation {
            initial_permissions,
            env: self.env.clone(),
            config: self.config.clone(),
            files,
            plugin_installations: resolved_plugins,
        })
    }

    pub fn to_initial_permission(
        &self,
        context: &RecipientMonomorphizationContext,
    ) -> AgentTypeInitialPermissions {
        resolve_initial_permission(self.initial_card.clone(), &self.files, context)
    }
}

pub fn resolve_initial_permission(
    initial_card: Option<ParsedInitialPermissionCard>,
    files: &[crate::model::app::ProvisionFile],
    context: &RecipientMonomorphizationContext,
) -> AgentTypeInitialPermissions {
    let mut permissions = initial_card
        .map(|card| card.resolve_recipients(context))
        .unwrap_or_else(|| {
            AgentTypeInitialPermissions::default_for_recipient(initial_permission_recipient(
                context,
            ))
        });
    let recipient = initial_permission_recipient(context).render();
    for file in files.iter().map(|file| &file.file) {
        let path = file.target_path.as_abs_str();
        let descendants = if path == "/" {
            "/**".to_string()
        } else {
            format!("{path}/**")
        };
        let verbs: &[&str] = match file.permissions.unwrap_or_default() {
            AgentFilePermissions::ReadOnly => &["read", "stat", "list"],
            AgentFilePermissions::ReadWrite => &["read", "stat", "list", "write", "delete"],
        };
        for verb in verbs {
            for resource in [path, descendants.as_str()] {
                permissions.lower_bound.positive.push(
                    parse_polymorphic_permission(&format!(
                        "filesystem(?agent) @ {recipient} : {verb} : {resource}"
                    ))
                    .expect("canonical initial file path must form a valid permission"),
                );
            }
        }
    }
    permissions
}

pub fn resolve_component_initial_permission(
    initial_card: Option<ParsedInitialPermissionCard>,
    files: &[crate::model::app::InitialComponentFile],
    context: &RecipientMonomorphizationContext,
) -> AgentTypeInitialPermissions {
    let mut permissions = initial_card
        .map(|card| card.resolve_recipients(context))
        .unwrap_or_else(|| {
            AgentTypeInitialPermissions::default_for_recipient(initial_permission_recipient(
                context,
            ))
        });
    let recipient = initial_permission_recipient(context).render();
    for file in files {
        append_initial_file_permissions(
            &mut permissions,
            file.target.path.as_abs_str(),
            file.target.permissions,
            &recipient,
        );
    }
    permissions
}

fn append_initial_file_permissions(
    permissions: &mut AgentTypeInitialPermissions,
    path: &str,
    file_permissions: AgentFilePermissions,
    recipient: &str,
) {
    let descendants = if path == "/" {
        "/**".to_string()
    } else {
        format!("{path}/**")
    };
    let verbs: &[&str] = match file_permissions {
        AgentFilePermissions::ReadOnly => &["read", "stat", "list"],
        AgentFilePermissions::ReadWrite => &["read", "stat", "list", "write", "delete"],
    };
    for verb in verbs {
        for resource in [path, descendants.as_str()] {
            permissions.lower_bound.positive.push(
                parse_polymorphic_permission(&format!(
                    "filesystem(?agent) @ {recipient} : {verb} : {resource}"
                ))
                .expect("canonical initial file path must form a valid permission"),
            );
        }
    }
}

pub fn initial_permission_from_manifest_card(
    initial_card: &app_raw::ManifestInitialCard,
) -> anyhow::Result<ParsedInitialPermissionCard> {
    ParsedInitialPermissionCard::from_grant_strings(
        initial_card.lower_bound.positive.clone(),
        initial_card.lower_bound.negative.clone(),
        initial_card.upper_bound.positive.clone(),
        initial_card.upper_bound.negative.clone(),
    )
    .map_err(anyhow::Error::msg)
}

pub fn tool_initial_permission_from_manifest_card(
    initial_card: Option<&app_raw::ManifestInitialCard>,
    context: &golem_common::model::card::ToolPermissionMonomorphizationContext,
) -> anyhow::Result<AgentTypeInitialPermissions> {
    let Some(card) = initial_card else {
        return Ok(AgentTypeInitialPermissions::from_patterns(
            golem_common::model::card::default_tool_initial_permission_grants(context),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
    };
    // A declaration has no agent or component recipient. Preserve polymorphic grants and
    // reject manifest recipient placeholders that require such an owner.
    serde_json::from_value(serde_json::to_value(card)?).map_err(|error| {
        anyhow::anyhow!(
            "Cannot resolve tool initialCard without an agent or component recipient: {error}"
        )
    })
}

/// The environment variables that hold the identity of the running agent: its ID and the name of
/// its agent type.
pub const AGENT_IDENTITY_ENV_VARS: [&str; 2] = ["GOLEM_AGENT_ID", "GOLEM_AGENT_TYPE"];

/// The least grant that lets an agent read its own environment variable `var`.
pub fn own_env_var_read_grant(var: &str) -> String {
    format!("env(?agent) @ ?agent : read : {var}")
}

/// Returns the [`AGENT_IDENTITY_ENV_VARS`] that the initial permissions do not let their holder
/// read.
///
/// The check evaluates the initial card alone, with the same card algebra the executor uses to
/// filter the environment of the agent, for a representative agent of the type.
///
/// The result is an approximation in both directions. Another card in the wallet of the agent can
/// grant the read, so the check can report a variable that the agent can read. A scope card or an
/// inherited card can also remove the read, so the check can miss a variable that the agent cannot
/// read.
pub fn unreadable_agent_identity_env_vars(
    permissions: &AgentTypeInitialPermissions,
    context: &RecipientMonomorphizationContext,
) -> Vec<&'static str> {
    let agent_type = match &context.owner {
        RecipientOwnerContext::AgentType(agent_type) => agent_type.clone(),
        RecipientOwnerContext::ComponentExternalToolOwner => {
            AgentTypeName(context.component.0.clone())
        }
    };
    let card = StoredCard::Polymorphic(permissions.to_polymorphic_card());
    AGENT_IDENTITY_ENV_VARS
        .into_iter()
        .filter(|var| !card_allows_own_env_var_read(&card, context, agent_type.clone(), var))
        .collect()
}

/// Returns whether the card lets an agent of the type read its own environment variable `var`.
///
/// A card reaches every agent of a type only through `?agent` or `Type(*)`, and neither depends
/// on the agent ID, so the representative agent has the nil ID.
fn card_allows_own_env_var_read(
    card: &StoredCard,
    context: &RecipientMonomorphizationContext,
    agent_type: AgentTypeName,
    var: &str,
) -> bool {
    let agent = AgentOwnerLeaf {
        agent_id: AgentId(Uuid::nil()),
        agent_type: Some(agent_type),
    };
    let agent_context = AgentPermissionMonomorphizationContext {
        account: context.account.clone(),
        application: context.application.clone(),
        environment: context.environment.clone(),
        component: context.component.clone(),
        agent: agent.clone(),
        owner: context.owner.clone(),
    };
    let read = PermissionTarget::Env(ClassPermissionTarget {
        verb: Some(EnvVerb::Read),
        owner: AgentOwnerPattern::Agent {
            account: context.account.clone(),
            application: context.application.clone(),
            environment: context.environment.clone(),
            component: context.component.clone(),
            agent: AgentOwnerLeafPattern::Agent(agent),
        },
        resource: EnvResourcePattern::VarName(EnvVarName(var.to_string())),
    });
    agent_effective_surface_from_wallet(&agent_context, [card])
        .authorize(&read)
        .unwrap_or(false)
}

/// Returns whether the SDK of the agent type reads the [`AGENT_IDENTITY_ENV_VARS`] from the
/// environment. The Scala SDK reads the metadata of the agent instead; an unknown language counts as
/// reading them.
pub fn agent_type_reads_identity_from_env(agent_type: &AgentTypeSchema) -> bool {
    GuestLanguage::from_string(&agent_type.source_language) != Some(GuestLanguage::Scala)
}

#[derive(Debug)]
pub struct ComponentDeployProperties {
    pub wasm_path: PathBuf,
    pub package_metadata: Option<golem_common::model::component::ComponentPackageMetadata>,
    pub oplog_processor_config:
        Option<golem_common::model::component_metadata::OplogProcessorConfigDeclaration>,
    pub static_config: Vec<crate::model::config::StaticConfigFieldView>,
    pub component_initial_card: Option<ParsedInitialPermissionCard>,
    pub component_env: BTreeMap<String, String>,
    pub component_files: Vec<InitialComponentFile>,
    pub component_plugins: Vec<app_raw::PluginInstallation>,
    pub agent_types: Vec<AgentTypeSchema>,
    pub tools: Vec<Tool>,
    pub tool_middlewares: Vec<golem_common::schema::tool::ToolMiddleware>,
    pub agent_type_configs: BTreeMap<AgentTypeName, AgentTypeManifestProvisionConfig>,
    pub tool_deployment_configs: BTreeMap<ToolName, ToolManifestDeploymentConfig>,
    pub tool_middleware_provision_configs: BTreeMap<
        golem_common::model::tool_middleware::ToolMiddlewareName,
        ToolManifestProvisionConfig,
    >,
}

impl ComponentDeployProperties {
    /// The components of the application that this component installs as oplog processors.
    pub fn processor_components(&self) -> impl Iterator<Item = &ComponentName> {
        let tools = self.tool_deployment_configs.values().map(|c| &c.provision);
        let middlewares = self.tool_middleware_provision_configs.values();
        self.component_plugins
            .iter()
            .chain(self.agent_type_configs.values().flat_map(|c| &c.plugins))
            .chain(tools.chain(middlewares).flat_map(|c| &c.plugins))
            .filter_map(|plugin| plugin.component.as_ref())
    }
}

/// The components in the order that staging has to follow: a component comes after every
/// processor component that it installs, because an installation pins the processor
/// component's revision that is staged when the installation is written. Components that no
/// installation relates keep their name order. Fails on a cycle of installations.
pub fn processor_staging_order(
    components: &BTreeMap<ComponentName, ComponentDeployProperties>,
) -> anyhow::Result<Vec<&ComponentName>> {
    fn visit<'a>(
        name: &'a ComponentName,
        components: &'a BTreeMap<ComponentName, ComponentDeployProperties>,
        path: &mut Vec<&'a ComponentName>,
        done: &mut BTreeSet<&'a ComponentName>,
        order: &mut Vec<&'a ComponentName>,
    ) -> anyhow::Result<()> {
        if done.contains(name) {
            return Ok(());
        }
        if let Some(start) = path.iter().position(|visited| *visited == name) {
            let cycle = path[start..]
                .iter()
                .chain([&name])
                .map(|component| component.0.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            bail!("Components install each other as oplog processors: {cycle}");
        }
        path.push(name);
        if let Some(properties) = components.get(name) {
            let processors = properties.processor_components().collect::<BTreeSet<_>>();
            for processor in processors {
                if let Some((processor, _)) = components.get_key_value(processor) {
                    visit(processor, components, path, done, order)?;
                }
            }
        }
        path.pop();
        done.insert(name);
        order.push(name);
        Ok(())
    }

    let mut order = Vec::with_capacity(components.len());
    let mut done = BTreeSet::new();
    for name in components.keys() {
        visit(name, components, &mut Vec::new(), &mut done, &mut order)?;
    }
    Ok(order)
}

#[derive(Debug)]
pub struct ResolvedManifestComponentsAndTools {
    pub components: BTreeMap<ComponentName, ComponentDeployProperties>,
    pub remote_tools: RemoteToolDeploymentPlan,
    pub tools_to_publish: BTreeSet<ToolName>,
    pub environment_tool_middleware_bindings:
        BTreeMap<ToolName, golem_common::model::tool::ToolBindingInput>,
    pub agent_tool_middleware_bindings:
        BTreeMap<AgentTypeName, BTreeMap<ToolName, golem_common::model::tool::ToolBindingInput>>,
}

#[derive(Debug, Default)]
pub struct RemoteToolDeploymentPlan {
    pub deployments: BTreeMap<ToolName, tool::RemoteToolDeployment>,
    pub diffable_deployments: BTreeMap<String, diff::HashOf<diff::RemoteToolDeployment>>,
    pub pending_initial_files: Vec<PendingRemoteInitialFile>,
}

#[derive(Debug, Default)]
pub struct RemoteToolMiddlewareDeploymentPlan {
    pub deployments: BTreeMap<
        golem_common::model::tool_middleware::ToolMiddlewareName,
        golem_common::model::tool_middleware::RemoteToolMiddlewareDeployment,
    >,
    pub diffable_deployments: BTreeMap<String, diff::HashOf<diff::RemoteToolMiddlewareDeployment>>,
    pub pending_initial_files: Vec<PendingRemoteInitialFile>,
}

#[derive(Debug)]
pub struct PendingRemoteInitialFile {
    pub content: Arc<tempfile::NamedTempFile>,
    pub content_hash: AgentFileContentHash,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct ToolManifestProvisionConfig {
    pub config: golem_common::model::json::NormalizedJsonValue,
    pub env: BTreeMap<String, String>,
    pub files: Vec<crate::model::app::ProvisionFile>,
    pub plugins: Vec<app_raw::PluginInstallation>,
}

#[derive(Clone, Debug)]
pub struct ToolManifestDeploymentConfig {
    pub tool: ToolName,
    pub provision: ToolManifestProvisionConfig,
    pub binding: golem_common::model::tool::ToolBindingInput,
    pub initial_permissions: AgentTypeInitialPermissions,
    pub components: BTreeSet<ComponentName>,
    pub agents: BTreeSet<AgentTypeName>,
}

pub fn initial_permission_recipient_context(
    environment: &ResolvedEnvironmentIdentity,
    component_name: &ComponentName,
    agent_type_name: &AgentTypeName,
) -> RecipientMonomorphizationContext {
    RecipientMonomorphizationContext {
        account: environment.server_environment.owner_account_email.clone(),
        application: environment.application_name.clone(),
        environment: environment.environment_name.clone(),
        component: component_name.clone(),
        owner: RecipientOwnerContext::AgentType(agent_type_name.clone()),
    }
}

pub fn component_initial_permission_recipient_context(
    environment: &ResolvedEnvironmentIdentity,
    component_name: &ComponentName,
) -> RecipientMonomorphizationContext {
    RecipientMonomorphizationContext {
        account: environment.server_environment.owner_account_email.clone(),
        application: environment.application_name.clone(),
        environment: environment.environment_name.clone(),
        component: component_name.clone(),
        owner: RecipientOwnerContext::ComponentExternalToolOwner,
    }
}

pub fn initial_permission_recipient(
    context: &RecipientMonomorphizationContext,
) -> RecipientPattern {
    let RecipientOwnerContext::AgentType(agent_type) = &context.owner else {
        return RecipientPattern::ComponentExternalToolOwner {
            account: context.account.clone(),
            application: context.application.clone(),
            environment: context.environment.clone(),
            component: context.component.clone(),
        };
    };
    RecipientPattern::Agent {
        account: context.account.clone(),
        application: context.application.clone(),
        environment: context.environment.clone(),
        component: context.component.clone(),
        agent_type: agent_type.clone(),
    }
}

pub fn show_exported_agents(
    agents: &[AgentTypeSchema],
    wrapper_naming: bool,
    show_dummy_return_type: bool,
) -> Vec<String> {
    agents
        .iter()
        .flat_map(|agent| render_exported_agent(agent, wrapper_naming, show_dummy_return_type))
        .collect()
}

pub fn show_exported_agent_constructors(
    agents: &[AgentTypeSchema],
    wrapper_naming: bool,
) -> Vec<String> {
    agents
        .iter()
        .filter(|agent| agent.kind != AgentTypeKind::HttpRouter)
        .map(|c| render_agent_constructor(c, wrapper_naming, true))
        .collect()
}

fn render_exported_agent(
    agent: &AgentTypeSchema,
    wrapper_naming: bool,
    show_dummy_return_type: bool,
) -> Vec<String> {
    let lang = SourceLanguage::from(agent.source_language.as_str());
    let mut result = Vec::new();
    result.push(render_agent_constructor_with_lang(
        agent,
        wrapper_naming,
        show_dummy_return_type,
        &lang,
    ));
    let agent_id = if wrapper_naming {
        format!("{}.", agent.type_name.0)
    } else {
        "  ".to_string()
    };
    for method in &agent.methods {
        let output = render_output_schema(&agent.schema, &method.output_schema, &lang);
        let input = render_input_schema(&agent.schema, &method.input_schema, &lang, true);
        if output.is_empty() {
            result.push(format!("{}{}({})", agent_id, method.name, input));
        } else {
            result.push(format!(
                "{}{}({}) -> {}",
                agent_id, method.name, input, output
            ));
        }
    }

    result
}

pub fn render_agent_constructor(
    agent: &AgentTypeSchema,
    wrapper_naming: bool,
    show_dummy_return_type: bool,
) -> String {
    let lang = SourceLanguage::from(agent.source_language.as_str());
    render_agent_constructor_with_lang(agent, wrapper_naming, show_dummy_return_type, &lang)
}

fn render_agent_constructor_with_lang(
    agent: &AgentTypeSchema,
    wrapper_naming: bool,
    show_dummy_return_type: bool,
    lang: &SourceLanguage,
) -> String {
    let dummy_return_type = if show_dummy_return_type {
        " agent constructor"
    } else {
        ""
    };
    let input = render_input_schema(&agent.schema, &agent.constructor.input_schema, lang, true);
    if wrapper_naming {
        format!(
            "{}({}){}",
            agent.type_name.0.clone(),
            input,
            dummy_return_type
        )
    } else {
        format!("{}({}){}", agent.type_name, input, dummy_return_type)
    }
}

fn render_param_name(name: &str, lang: &SourceLanguage) -> String {
    match lang {
        SourceLanguage::Rust => name.to_snake_case(),
        // Go keeps the parameter names as the schema has them.
        SourceLanguage::Go => name.to_string(),
        SourceLanguage::TypeScript
        | SourceLanguage::Scala
        | SourceLanguage::MoonBit
        | SourceLanguage::Other(_) => name.to_lower_camel_case(),
    }
}

pub(crate) fn render_input_schema(
    graph: &SchemaGraph,
    input: &InputSchema,
    lang: &SourceLanguage,
    show_param_names: bool,
) -> String {
    input
        .fields()
        .iter()
        .map(|field| {
            let rendered_type = render_type_for_language(lang, graph, &field.schema, true);
            if show_param_names {
                format!(
                    "{}: {}",
                    render_param_name(&field.name, lang),
                    rendered_type
                )
            } else {
                rendered_type
            }
        })
        .join(", ")
}

pub(crate) fn render_output_schema(
    graph: &SchemaGraph,
    output: &OutputSchema,
    lang: &SourceLanguage,
) -> String {
    match output {
        OutputSchema::Unit => String::new(),
        OutputSchema::Single(ty) => render_type_for_language(lang, graph, ty, true),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentListView {
    pub components: Vec<ComponentView>,
}

impl Masked for ComponentListView {
    fn masked(mut self, config: MaskingConfig) -> anyhow::Result<Self> {
        self.components = self
            .components
            .into_iter()
            .map(|component| component.masked(config))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(self)
    }
}

impl StructuredOutput for ComponentListView {
    const KIND: &'static str = "component.list";

    fn serialize_masked<S>(self, serializer: S, config: MaskingConfig) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.masked(config)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl TextOutput for ComponentListView {
    fn log(&self) {
        let mut table = new_table_full_condensed(vec![
            Column::new("Name"),
            Column::new("Revision").fixed_right(),
            Column::new("Size").fixed_right(),
            Column::new("Exports").fixed_right(),
        ]);
        for comp in &self.components {
            table.add_row(vec![
                comp.component_name.to_string(),
                comp.component_revision.to_string(),
                format_binary_size(&comp.component_size),
                comp.exports.len().to_string(),
            ]);
        }
        log_table(table);
    }

    fn log_masked(self, config: MaskingConfig) -> anyhow::Result<()> {
        self.masked(config)?.log();
        Ok(())
    }
}

fn component_view_fields(view: &ComponentView) -> Vec<(String, String)> {
    let mut fields = FieldsBuilder::new();

    fields
        .fmt_field("Component name", &view.component_name, format_main_id)
        .fmt_field("Component ID", &view.component_id, format_id)
        .fmt_field("Component revision", &view.component_revision, format_id)
        .fmt_field("Environment ID", &view.environment_id, format_id)
        .fmt_field("Component size", &view.component_size, format_binary_size)
        .fmt_field("Created at", &view.created_at, |d| d.to_string())
        .fmt_field("Exports", &view.exports, |e| format_exports(e.as_slice()))
        .fmt_field_optional(
            "Initial file system",
            view.files.as_slice(),
            !view.files.is_empty(),
            format_files,
        );

    for (agent_type_name, provision_config) in &view.agent_type_provision_configs {
        let prefix = format!("[{}] ", agent_type_name.0);
        fields
            .fmt_field_optional(
                &format!("{}Environment", prefix),
                &provision_config.env,
                !provision_config.env.is_empty(),
                format_env,
            )
            .fmt_field_optional(
                &format!("{}Agent config", prefix),
                provision_config.config.as_slice(),
                !provision_config.config.is_empty(),
                format_typed_config,
            )
            .fmt_field_optional(
                &format!("{}Initial file system", prefix),
                provision_config.files.as_slice(),
                !provision_config.files.is_empty(),
                format_files,
            )
            .fmt_field_optional(
                &format!("{}Plugins", prefix),
                provision_config.plugins.as_slice(),
                !provision_config.plugins.is_empty(),
                format_plugins,
            )
            .fmt_field_optional(
                &format!("{}Initial permissions", prefix),
                &provision_config.initial_permissions,
                !initial_permission_is_empty(&provision_config.initial_permissions),
                format_initial_permission,
            );
    }

    fields
        .fmt_field_optional("Tools", &view.tools, !view.tools.is_empty(), |tools| {
            tools
                .iter()
                .map(|(name, tool)| format!("{} {}", name, tool.definition.version))
                .join("\n")
        })
        .fmt_field_optional(
            "Tool middlewares",
            &view.tool_middlewares,
            !view.tool_middlewares.is_empty(),
            |middlewares| {
                middlewares
                    .iter()
                    .map(|(name, middleware)| format!("{} {}", name, middleware.definition.version))
                    .join("\n")
            },
        );
    for (name, tool) in &view.tools {
        tool_provision_fields(
            &mut fields,
            &format!("[tool {name}] "),
            &tool.configuration.provision,
        );
    }
    for (name, middleware) in &view.tool_middlewares {
        tool_provision_fields(
            &mut fields,
            &format!("[tool middleware {name}] "),
            &middleware.provision,
        );
    }

    fields.build()
}

fn tool_provision_fields(
    fields: &mut FieldsBuilder,
    prefix: &str,
    provision: &ToolProvisionConfig,
) {
    fields
        .fmt_field_optional(
            &format!("{prefix}Environment"),
            &provision.env,
            !provision.env.is_empty(),
            format_env,
        )
        .fmt_field_optional(
            &format!("{prefix}Config"),
            &provision.config.0,
            provision.config.0 != serde_json::json!({}),
            |config| config.to_string(),
        )
        .fmt_field_optional(
            &format!("{prefix}Initial file system"),
            provision.files.as_slice(),
            !provision.files.is_empty(),
            format_files,
        )
        .fmt_field_optional(
            &format!("{prefix}Plugins"),
            provision.plugins.as_slice(),
            !provision.plugins.is_empty(),
            format_plugins,
        );
}

fn initial_permission_is_empty(card: &PolymorphicCard) -> bool {
    card.lower_positive.is_empty()
        && card.lower_negative.is_empty()
        && card.upper_positive.is_empty()
        && card.upper_negative.is_empty()
}

fn format_initial_permission(card: &PolymorphicCard) -> String {
    let mut sections = Vec::new();
    push_initial_permission_section(&mut sections, "lower positive", &card.lower_positive);
    push_initial_permission_section(&mut sections, "lower negative", &card.lower_negative);
    push_initial_permission_section(&mut sections, "upper positive", &card.upper_positive);
    push_initial_permission_section(&mut sections, "upper negative", &card.upper_negative);
    sections.join("\n")
}

fn push_initial_permission_section(
    sections: &mut Vec<String>,
    name: &str,
    permissions: &[golem_common::model::card::PolymorphicPermissionPattern],
) {
    if permissions.is_empty() {
        return;
    }

    let grants = permissions
        .iter()
        .map(|permission| {
            permission
                .render()
                .unwrap_or_else(|error| format!("<failed to render grant: {error}>"))
        })
        .map(|grant| format!("  - {grant}"))
        .collect::<Vec<_>>()
        .join("\n");
    sections.push(format!("{name}:\n{grants}"));
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentCreateView(pub ComponentView);

impl Masked for ComponentCreateView {
    fn masked(self, config: MaskingConfig) -> anyhow::Result<Self> {
        Ok(Self(self.0.masked(config)?))
    }
}

impl MessageWithFields for ComponentCreateView {
    fn message(&self) -> String {
        format!(
            "Created new component {}",
            format_message_highlight(&self.0.component_name)
        )
    }

    fn fields(&self) -> Vec<(String, String)> {
        component_view_fields(&self.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentUpdateView(pub ComponentView);

impl Masked for ComponentUpdateView {
    fn masked(self, config: MaskingConfig) -> anyhow::Result<Self> {
        Ok(Self(self.0.masked(config)?))
    }
}

impl MessageWithFields for ComponentUpdateView {
    fn message(&self) -> String {
        format!(
            "Updated component {} to revision {}",
            format_message_highlight(&self.0.component_name),
            format_message_highlight(&self.0.component_revision),
        )
    }

    fn fields(&self) -> Vec<(String, String)> {
        component_view_fields(&self.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentGetView(pub ComponentView);

impl Masked for ComponentGetView {
    fn masked(self, config: MaskingConfig) -> anyhow::Result<Self> {
        Ok(Self(self.0.masked(config)?))
    }
}

impl MessageWithFields for ComponentGetView {
    fn message(&self) -> String {
        format!(
            "Got metadata for component {}",
            format_message_highlight(&self.0.component_name)
        )
    }

    fn fields(&self) -> Vec<(String, String)> {
        component_view_fields(&self.0)
    }
}

impl StructuredOutput for ComponentGetView {
    const KIND: &'static str = "component.get";

    fn serialize_masked<S>(self, serializer: S, config: MaskingConfig) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.masked(config)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentManifestTraceView {
    pub component_name: ComponentName,
    pub manifest_only: bool,
    pub properties: ComponentLayerProperties,
    pub resolved_config: Option<Vec<StaticConfigFieldView>>,
    /// The resolved layers of each agent type of the component. Empty in manifest-only mode.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<AgentTypeName, AgentLayerProperties>,
}

impl StructuredOutput for ComponentManifestTraceView {
    const KIND: &'static str = "component.manifest-trace";

    fn serialize_masked<S>(self, serializer: S, config: MaskingConfig) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.masked(config)
            .map_err(S::Error::custom)?
            .serialize(serializer)
    }
}

impl TextOutput for ComponentManifestTraceView {
    fn log(&self) {
        log_manifest_trace_properties(&self.properties);
        for (agent_type_name, properties) in &self.agents {
            log_manifest_trace_agent_header(agent_type_name);
            log_manifest_trace_properties(properties);
        }
        if let Some(resolved_config) = &self.resolved_config {
            log_manifest_trace_properties(&serde_json::json!({"resolvedConfig": resolved_config}));
        }
    }

    fn log_masked(self, config: MaskingConfig) -> anyhow::Result<()> {
        self.masked(config)?.log();
        Ok(())
    }
}

impl Masked for ComponentManifestTraceView {
    fn masked(mut self, config: MaskingConfig) -> anyhow::Result<Self> {
        if !config.show_secrets {
            self.properties
                .config
                .for_each_value_mut(mask_json_leaf_values);
            self.properties
                .env
                .for_each_value_mut(|key, value| mask_manifest_env(key, value));
            self.properties
                .plugins
                .for_each_value_mut(mask_manifest_plugin);
            for properties in self.agents.values_mut() {
                properties.config.for_each_value_mut(mask_json_leaf_values);
                properties
                    .env
                    .for_each_value_mut(|key, value| mask_manifest_env(key, value));
                properties.plugins.for_each_value_mut(mask_manifest_plugin);
            }
            if let Some(fields) = &mut self.resolved_config {
                for field in fields {
                    mask_json_leaf_values(&mut field.fill.0);
                }
            }
        }
        Ok(self)
    }
}

fn mask_manifest_env(key: &str, value: &mut String) {
    if is_sensitive_key(key) {
        *value = mask_secret();
    }
}

fn mask_manifest_plugin(plugin: &mut app_raw::PluginInstallation) {
    for (key, value) in &mut plugin.parameters {
        if is_sensitive_key(key) {
            *value = Value::String(mask_secret());
        } else if value.is_object() || value.is_array() {
            mask_json_leaf_values(value);
        }
    }
}

fn log_manifest_trace_agent_header(agent_type_name: &AgentTypeName) {
    logln("");
    logln(format!(
        "Agent type {}:",
        agent_type_name.0.log_color_highlight()
    ));
}

fn log_manifest_trace_properties(properties: &impl Serialize) {
    let rendered = if SHOULD_COLORIZE.should_colorize() {
        to_colored_json(properties)
    } else {
        serde_json::to_string_pretty(properties).map_err(Into::into)
    };

    log_manifest_trace_rendered(rendered);
}

fn log_manifest_trace_rendered(rendered: anyhow::Result<String>) {
    match rendered {
        Ok(rendered) => {
            for line in rendered.lines() {
                logln(line);
            }
        }
        Err(error) => logln(format!("<failed to render manifest trace: {error:#}>")),
    }
}

fn format_files(files: &[InitialAgentFile]) -> String {
    files
        .iter()
        .map(|file| {
            format!(
                "{} {} {} {}",
                file.permissions.as_compact_str(),
                file.path.as_path().as_str().log_color_highlight(),
                format_binary_size(&file.size),
                file.content_hash.0.to_string().black()
            )
        })
        .join("\n")
}

fn format_plugins(plugins: &[InstalledPlugin]) -> String {
    plugins
        .iter()
        .map(|plugin| {
            let plugin_id = format!(
                "{}: {}/{}",
                plugin.priority,
                plugin.plugin_name.log_color_highlight(),
                plugin.plugin_version.log_color_highlight(),
            );

            if plugin.parameters.is_empty() {
                plugin_id
            } else {
                format!(
                    "{}:\n{}",
                    plugin_id,
                    plugin
                        .parameters
                        .iter()
                        .map(|(k, v)| format!("  {}={}", k, v))
                        .join("\n")
                )
            }
        })
        .join("\n")
}

fn format_typed_config(config: &[ConfigBinding]) -> String {
    config
        .iter()
        .map(|entry| {
            let key = entry.path.join(".");
            let ConfigBindingSource::Static(value) = &entry.value_source;
            let value = golem_schema::schema::render::to_json_value(
                value.graph(),
                value.root_type(),
                value.value(),
            )
            .map(|v| v.to_string())
            .unwrap_or_else(|_| "<invalid>".to_string());
            format!("{}={}", key.log_color_highlight(), value)
        })
        .join("\n")
}

pub fn format_component_applied_layers(
    applied_layers: &[(ComponentLayerId, Option<String>)],
) -> String {
    applied_layers
        .iter()
        .map(|(id, selection)| match selection {
            Some(selection) => {
                format!("{}[{}]", id.name(), selection.as_str())
            }
            None => id.name().to_string(),
        })
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::{
        AgentTypeManifestProvisionConfig, ParsedInitialPermissionCard,
        agent_type_reads_identity_from_env, app_raw, resolve_initial_permission,
        show_exported_agent_constructors, unreadable_agent_identity_env_vars,
    };
    use golem_common::model::account::AccountEmail;
    use golem_common::model::agent::{AgentMode, AgentTypeName, Snapshotting};
    use golem_common::model::application::ApplicationName;
    use golem_common::model::card::owner::{AgentOwnerLeafPattern, PolymorphicAgentOwnerPattern};
    use golem_common::model::card::recipient::{
        PolymorphicAgentRecipientPattern, PolymorphicRecipientPattern,
        RecipientMonomorphizationContext, RecipientOwnerContext, RecipientPattern,
    };
    use golem_common::model::card::{
        AgentMethodName, AgentResourcePattern, AgentVerb, PolymorphicManifestPermissionPattern,
    };
    use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath, ComponentName};
    use golem_common::model::environment::EnvironmentName;
    use golem_common::schema::{
        AgentConstructorSchema, AgentTypeKind, AgentTypeSchema, InputSchema, SchemaGraph,
    };
    use golem_schema::Empty;
    use test_r::test;

    #[test]
    fn manifest_grants_refuse_a_path_longer_than_a_permission_card_allows() {
        let grant = |segments: usize| {
            format!(
                "filesystem(?agent) @ ?agent : read : {}",
                "/a".repeat(segments)
            )
        };
        assert!(
            ParsedInitialPermissionCard::from_grant_strings(
                vec![grant(256)],
                Vec::new(),
                Vec::new(),
                Vec::new()
            )
            .is_ok()
        );
        let error = ParsedInitialPermissionCard::from_grant_strings(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![grant(10_000)],
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(
                "the path pattern has 10000 segments; a permission card allows at most 256"
            ),
            "{error}"
        );
        assert!(error.len() < 300, "{error}");
    }

    #[test]
    fn tool_initial_card_preserves_polymorphic_grants_and_explicit_empty_replacement() {
        let card: app_raw::ManifestInitialCard = serde_json::from_value(serde_json::json!({
            "lowerBound": {"positive": ["filesystem(?agent) @ * : read : /data/**"]},
            "upperBound": {"negative": ["filesystem(?agent) @ * : write : /secret/**"]}
        }))
        .unwrap();
        let context = tool_context("report-west");
        let permissions =
            super::tool_initial_permission_from_manifest_card(Some(&card), &context).unwrap();
        assert_eq!(permissions.lower_bound.positive.len(), 1);
        assert_eq!(permissions.upper_bound.negative.len(), 1);
        assert_eq!(
            permissions.lower_bound.positive[0].render().unwrap(),
            card.lower_bound.positive[0]
        );
        assert_eq!(
            permissions.upper_bound.negative[0].render().unwrap(),
            card.upper_bound.negative[0]
        );
        let empty: app_raw::ManifestInitialCard =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(
            super::tool_initial_permission_from_manifest_card(Some(&empty), &context).unwrap(),
            golem_common::model::component::AgentTypeInitialPermissions::default(),
        );
    }

    #[test]
    fn tool_initial_card_does_not_invent_a_component_recipient() {
        let card: app_raw::ManifestInitialCard = serde_json::from_value(serde_json::json!({
            "lowerBound": {"positive": ["filesystem(?agent) @ ?component/* : read : /data/**"]}
        }))
        .unwrap();
        assert!(
            super::tool_initial_permission_from_manifest_card(Some(&card), &tool_context("report"))
                .is_err()
        );
    }

    fn tool_context(
        name: &str,
    ) -> golem_common::model::card::ToolPermissionMonomorphizationContext {
        golem_common::model::card::ToolPermissionMonomorphizationContext {
            account: AccountEmail::new("consumer@example.com"),
            application: ApplicationName("shop".to_string()),
            environment: EnvironmentName("prod".to_string()),
            tool_name: name.try_into().unwrap(),
        }
    }

    #[test]
    fn omitted_tool_initial_card_uses_the_consumer_declaration_identity() {
        for name in ["report-west", "report-east"] {
            let context = tool_context(name);
            let permissions =
                super::tool_initial_permission_from_manifest_card(None, &context).unwrap();
            assert!(!permissions.lower_bound.positive.is_empty());
            assert!(
                permissions
                    .lower_bound
                    .positive
                    .iter()
                    .all(|grant| { grant.recipient() == &context.recipient() })
            );
            let filesystem = permissions
                .lower_bound
                .positive
                .iter()
                .find_map(|grant| match grant {
                    golem_common::model::card::PolymorphicPermissionPattern::Filesystem(
                        pattern,
                    ) => Some(&pattern.owner),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                filesystem,
                &golem_common::model::card::owner::PolymorphicFilesystemOwnerPattern::Tool(
                    golem_common::model::card::owner::PolymorphicToolOwnerPattern::Concrete(
                        context.owner_pattern()
                    ),
                )
            );
        }
    }

    fn manifest_card() -> ParsedInitialPermissionCard {
        ParsedInitialPermissionCard::from_grant_strings(
            vec![
                "agent(?env/payment-svc/*) @ ?component/* : * : *".to_string(),
                "agent(?env/payment-svc/PaymentAgent(*)) @ ?agent : invoke : charge".to_string(),
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap()
    }

    fn agent_type(kind: AgentTypeKind, name: &str) -> AgentTypeSchema {
        AgentTypeSchema {
            kind,
            type_name: AgentTypeName(name.to_string()),
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(vec![]),
            },
            methods: vec![],
            dependencies: vec![],
            mode: AgentMode::Durable,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config: vec![],
            a2a: None,
        }
    }

    #[test]
    fn tooling_corpus_controls_constructor_discovery_by_kind() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../golem-service-base/tests/fixtures/http-handlers/corpus.json"
        ))
        .unwrap();

        for id in ["tooling-router-discovery", "tooling-name-not-kind"] {
            let case = corpus["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["id"] == id)
                .unwrap();
            let kind = match case["input"]["kind"].as_str().unwrap() {
                "regular" => AgentTypeKind::Regular,
                "http-router" => AgentTypeKind::HttpRouter,
                other => panic!("{id}: unsupported agent kind {other}"),
            };
            let name = case["input"]["name"].as_str().unwrap_or("Router");
            let constructors = show_exported_agent_constructors(&[agent_type(kind, name)], true);

            assert_eq!(
                !constructors.is_empty(),
                case["expect"]["included"].as_bool().unwrap(),
                "{id}"
            );
        }
    }

    #[test]
    fn parsed_initial_permission_card_golden() {
        let card = manifest_card();

        assert_eq!(card.lower_positive.len(), 2);
        match &card.lower_positive[0] {
            PolymorphicManifestPermissionPattern::Agent(pattern) => {
                assert_eq!(
                    pattern.owner,
                    PolymorphicAgentOwnerPattern::EnvComponentAgents {
                        component: ComponentName("payment-svc".to_string())
                    }
                );
                assert_eq!(
                    pattern.recipient,
                    PolymorphicRecipientPattern::Agent(
                        PolymorphicAgentRecipientPattern::ComponentAgents
                    )
                );
                assert_eq!(pattern.verb, None);
                assert_eq!(pattern.resource, AgentResourcePattern::Any);
            }
            other => panic!("unexpected first grant: {other:?}"),
        }
        match &card.lower_positive[1] {
            PolymorphicManifestPermissionPattern::Agent(pattern) => {
                assert_eq!(
                    pattern.owner,
                    PolymorphicAgentOwnerPattern::EnvAgent {
                        component: ComponentName("payment-svc".to_string()),
                        agent: AgentOwnerLeafPattern::AgentTypeWildcard(AgentTypeName(
                            "PaymentAgent".to_string()
                        ))
                    }
                );
                assert_eq!(
                    pattern.recipient,
                    PolymorphicRecipientPattern::Agent(PolymorphicAgentRecipientPattern::Agent)
                );
                assert_eq!(pattern.verb, Some(AgentVerb::Invoke));
                assert_eq!(
                    pattern.resource,
                    AgentResourcePattern::Method(AgentMethodName("charge".to_string()))
                );
            }
            other => panic!("unexpected second grant: {other:?}"),
        }
    }

    #[test]
    fn initial_permission_card_expands_legacy_agent_debug_alias() {
        let card = ParsedInitialPermissionCard::from_grant_strings(
            vec!["agent(?env/payment-svc/PaymentAgent(*)) @ ?agent : debug : *".to_string()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        assert_eq!(card.lower_positive.len(), 8);
        assert_eq!(
            card.lower_positive
                .iter()
                .map(|grant| grant.render().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "oplog(?env/payment-svc/PaymentAgent(*)) @ ?agent : read : *",
                "agent(?env/payment-svc/PaymentAgent(*)) @ ?agent : view : ",
                "filesystem(?env/payment-svc/PaymentAgent(*)) @ ?agent : read : /**",
                "env(?env/payment-svc/PaymentAgent(*)) @ ?agent : read : *",
                "config(?env/payment-svc/PaymentAgent(*)) @ ?agent : read : *",
                "agent(?env/payment-svc/PaymentAgent(*)) @ ?agent : fork : ",
                "agent(?env/payment-svc/PaymentAgent(*)) @ ?agent : simulate-crash : ",
                "agent(?env/payment-svc/PaymentAgent(*)) @ ?agent : resume : ",
            ]
        );
    }

    #[test]
    fn parsed_initial_permission_card_monomorphizes_recipients() {
        let context = test_context();

        let initial_permission = manifest_card().resolve_recipients(&context);
        let rendered = initial_permission
            .lower_bound
            .positive
            .into_iter()
            .map(|p| p.render().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                "agent(?env/payment-svc/*) @ account@example.com/shop/prod/cart-svc/* : * : *",
                "agent(?env/payment-svc/PaymentAgent(*)) @ account@example.com/shop/prod/cart-svc/Cart : invoke : charge",
            ]
        );
    }

    #[test]
    fn default_initial_permission_card_uses_agent_recipient() {
        let context = test_context();
        let initial_permission =
            AgentTypeManifestProvisionConfig::default().to_initial_permission(&context);
        let RecipientOwnerContext::AgentType(agent_type) = context.owner else {
            panic!("expected agent context")
        };
        let expected = RecipientPattern::Agent {
            account: context.account,
            application: context.application,
            environment: context.environment,
            component: context.component,
            agent_type,
        };

        assert!(
            initial_permission
                .lower_bound
                .positive
                .iter()
                .all(|permission| permission.recipient() == &expected)
        );
    }

    #[test]
    fn component_initial_permission_recipient_is_isolated_from_real_agent_owner() {
        let mut context = test_context();
        context.owner = RecipientOwnerContext::ComponentExternalToolOwner;
        let permissions = resolve_initial_permission(None, &[], &context);
        let expected = RecipientPattern::ComponentExternalToolOwner {
            account: context.account,
            application: context.application,
            environment: context.environment,
            component: context.component,
        };

        assert!(
            permissions
                .lower_bound
                .positive
                .iter()
                .all(|permission| permission.recipient() == &expected)
        );
    }

    #[test]
    fn initial_files_add_matching_filesystem_permissions() {
        let context = test_context();
        let config = AgentTypeManifestProvisionConfig {
            files: vec![crate::model::app::ProvisionFile {
                source: "golem.yaml".into(),
                file: app_raw::InitialComponentFile {
                    source_path: "assets".to_string(),
                    target_path: CanonicalFilePath::from_abs_str("/assets").unwrap(),
                    permissions: Some(AgentFilePermissions::ReadWrite),
                },
            }],
            ..Default::default()
        };

        let permissions = config.to_initial_permission(&context);
        assert!(permissions.upper_bound.positive.is_empty());

        let rendered = permissions
            .lower_bound
            .positive
            .into_iter()
            .filter_map(|permission| permission.render().ok())
            .filter(|permission| permission.contains(": /assets"))
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : read : /assets",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : read : /assets/**",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : stat : /assets",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : stat : /assets/**",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : list : /assets",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : list : /assets/**",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : write : /assets",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : write : /assets/**",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : delete : /assets",
                "filesystem(?agent) @ account@example.com/shop/prod/cart-svc/Cart : delete : /assets/**",
            ]
        );
    }

    const FILESYSTEM_READ: &str = "filesystem(?agent) @ ?agent : read : /**";
    const NETWORK_CONNECT: &str = "network() @ ?agent : connect : api.openai.com:443";
    const ENV_READ_ANY: &str = "env(?agent) @ ?agent : read : *";

    fn parsed_card(
        lower_positive: &[&str],
        lower_negative: &[&str],
        upper_positive: &[&str],
        upper_negative: &[&str],
    ) -> ParsedInitialPermissionCard {
        let grants = |grants: &[&str]| grants.iter().map(|grant| grant.to_string()).collect();
        ParsedInitialPermissionCard::from_grant_strings(
            grants(lower_positive),
            grants(lower_negative),
            grants(upper_positive),
            grants(upper_negative),
        )
        .unwrap()
    }

    const AGENT_ID_READ: &str = "env(?agent) @ ?agent : read : GOLEM_AGENT_ID";
    const AGENT_TYPE_READ: &str = "env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE";
    const BOTH: [&str; 2] = ["GOLEM_AGENT_ID", "GOLEM_AGENT_TYPE"];

    fn unreadable_identity_vars(
        lower_positive: &[&str],
        lower_negative: &[&str],
        upper_positive: &[&str],
        upper_negative: &[&str],
    ) -> Vec<&'static str> {
        let context = test_context();
        let card = parsed_card(
            lower_positive,
            lower_negative,
            upper_positive,
            upper_negative,
        );
        let permissions = resolve_initial_permission(Some(card), &[], &context);
        unreadable_agent_identity_env_vars(&permissions, &context)
    }

    #[test]
    fn card_without_env_grant_reads_no_identity_var() {
        assert_eq!(
            unreadable_identity_vars(&[FILESYSTEM_READ, NETWORK_CONNECT], &[], &[], &[]),
            BOTH
        );
    }

    #[test]
    fn card_with_both_identity_read_grants_reads_both() {
        assert!(
            unreadable_identity_vars(
                &[FILESYSTEM_READ, AGENT_ID_READ, AGENT_TYPE_READ],
                &[],
                &[],
                &[]
            )
            .is_empty()
        );
    }

    #[test]
    fn card_with_only_the_agent_id_read_grant_does_not_read_the_agent_type() {
        assert_eq!(
            unreadable_identity_vars(&[AGENT_ID_READ], &[], &[], &[]),
            ["GOLEM_AGENT_TYPE"]
        );
    }

    #[test]
    fn card_with_env_read_of_any_variable_reads_both() {
        assert!(unreadable_identity_vars(&[ENV_READ_ANY], &[], &[], &[]).is_empty());
    }

    #[test]
    fn card_with_any_env_verb_and_variable_reads_both() {
        assert!(
            unreadable_identity_vars(&["env(?agent) @ ?agent : * : *"], &[], &[], &[]).is_empty()
        );
    }

    #[test]
    fn card_with_env_grant_on_every_agent_of_the_type_reads_both() {
        assert!(
            unreadable_identity_vars(
                &["env(?component/Cart(*)) @ ?agent : read : *"],
                &[],
                &[],
                &[]
            )
            .is_empty()
        );
    }

    #[test]
    fn card_with_env_grant_on_every_agent_of_another_type_reads_no_identity_var() {
        assert_eq!(
            unreadable_identity_vars(
                &["env(?component/Other(*)) @ ?agent : read : *"],
                &[],
                &[],
                &[]
            ),
            BOTH
        );
    }

    #[test]
    fn card_with_env_grant_for_another_variable_reads_no_identity_var() {
        assert_eq!(
            unreadable_identity_vars(
                &["env(?agent) @ ?agent : read : GOLEM_AGENT_KEY"],
                &[],
                &[],
                &[]
            ),
            BOTH
        );
    }

    #[test]
    fn card_with_env_grant_on_another_owner_reads_no_identity_var() {
        assert_eq!(
            unreadable_identity_vars(
                &["env(?env/other-svc/Other(*)) @ ?agent : read : *"],
                &[],
                &[],
                &[]
            ),
            BOTH
        );
    }

    #[test]
    fn card_with_env_grant_for_another_recipient_reads_no_identity_var() {
        assert_eq!(
            unreadable_identity_vars(
                &["env(?agent) @ ?component/Other : read : *"],
                &[],
                &[],
                &[]
            ),
            BOTH
        );
    }

    #[test]
    fn lower_bound_negative_grant_excludes_its_variable() {
        assert_eq!(
            unreadable_identity_vars(&[ENV_READ_ANY], &[AGENT_ID_READ], &[], &[]),
            ["GOLEM_AGENT_ID"]
        );
    }

    #[test]
    fn upper_bound_negative_grant_excludes_its_variable() {
        assert_eq!(
            unreadable_identity_vars(&[ENV_READ_ANY], &[], &[], &[AGENT_TYPE_READ]),
            ["GOLEM_AGENT_TYPE"]
        );
    }

    #[test]
    fn upper_bound_without_env_grant_excludes_both() {
        assert_eq!(
            unreadable_identity_vars(&[ENV_READ_ANY], &[], &[FILESYSTEM_READ], &[]),
            BOTH
        );
    }

    #[test]
    fn default_card_reads_both() {
        let context = test_context();
        let permissions = resolve_initial_permission(None, &[], &context);

        assert!(unreadable_agent_identity_env_vars(&permissions, &context).is_empty());
    }

    #[test]
    fn only_scala_agent_types_do_not_read_identity_from_env() {
        let with_language = |language: &str| AgentTypeSchema {
            source_language: language.to_string(),
            ..agent_type(AgentTypeKind::Regular, "Cart")
        };

        for language in ["rust", "typescript", "go", "moonbit", "", "unknown"] {
            assert!(
                agent_type_reads_identity_from_env(&with_language(language)),
                "{language}"
            );
        }
        assert!(!agent_type_reads_identity_from_env(&with_language("scala")));
    }

    fn test_context() -> RecipientMonomorphizationContext {
        RecipientMonomorphizationContext {
            account: AccountEmail::new("Account@Example.com"),
            application: ApplicationName("shop".to_string()),
            environment: EnvironmentName("prod".to_string()),
            component: ComponentName("cart-svc".to_string()),
            owner: RecipientOwnerContext::AgentType(AgentTypeName("Cart".to_string())),
        }
    }

    fn properties_installing(processors: &[&str]) -> super::ComponentDeployProperties {
        super::ComponentDeployProperties {
            wasm_path: Default::default(),
            package_metadata: None,
            oplog_processor_config: None,
            static_config: Vec::new(),
            component_initial_card: None,
            component_env: Default::default(),
            component_files: Vec::new(),
            component_plugins: processors
                .iter()
                .map(|processor| app_raw::PluginInstallation {
                    installation_name: format!("install-{processor}"),
                    account: None,
                    name: None,
                    version: None,
                    component: Some(ComponentName((*processor).to_string())),
                    parameters: Default::default(),
                })
                .collect(),
            agent_types: Vec::new(),
            tools: Vec::new(),
            tool_middlewares: Vec::new(),
            agent_type_configs: Default::default(),
            tool_deployment_configs: Default::default(),
            tool_middleware_provision_configs: Default::default(),
        }
    }

    fn manifest(
        installs: &[(&str, &[&str])],
    ) -> std::collections::BTreeMap<ComponentName, super::ComponentDeployProperties> {
        installs
            .iter()
            .map(|(name, processors)| {
                (
                    ComponentName((*name).to_string()),
                    properties_installing(processors),
                )
            })
            .collect()
    }

    #[test]
    fn staging_order_puts_a_processor_component_before_the_components_that_install_it() {
        // a-consumer installs b-middle, which installs c-leaf: the name order is the reverse.
        let components = manifest(&[
            ("a-consumer", &["b-middle"]),
            ("b-middle", &["c-leaf"]),
            ("c-leaf", &[]),
            ("d-unrelated", &[]),
        ]);

        let order = super::processor_staging_order(&components).unwrap();

        assert_eq!(
            order.iter().map(|name| name.0.as_str()).collect::<Vec<_>>(),
            ["c-leaf", "b-middle", "a-consumer", "d-unrelated"]
        );
    }

    #[test]
    fn staging_order_refuses_components_that_install_each_other() {
        let components = manifest(&[("a", &["b"]), ("b", &["a"])]);

        let error = super::processor_staging_order(&components).unwrap_err();

        assert!(error.to_string().contains("a -> b -> a"), "{error}");
    }
}

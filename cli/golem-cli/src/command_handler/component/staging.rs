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

use crate::app::build::extract_component_metadata::extract_and_store_component_metadata;
use crate::app::context::{ApplicationContext, BuildContext};
use crate::command_handler::component::ifs::{
    ComponentFilesArchive, IfsFileManager, expand_component_files,
    resolve_archive_paths_for_sources,
};
use crate::log::LogColorize;
use crate::model::app::{
    Agents, BuildConfig, CanonicalFilePathWithPermissions, InitialComponentFile,
    InitialComponentFileSource,
};
use crate::model::app_raw;
use crate::model::component::{AgentTypeManifestProvisionConfig, ComponentDeployProperties};
use crate::model::component::{
    component_initial_permission_recipient_context, initial_permission_recipient_context,
    resolve_component_initial_permission,
};
use crate::model::deploy::ComponentUploadSize;
use crate::model::environment::ResolvedEnvironmentIdentity;
use crate::model::plugin::PluginGrantKey;
use anyhow::{Context as AnyhowContext, anyhow};
use golem_client::model::EnvironmentPluginGrantWithDetails;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::component::{
    AgentFileOptions, AgentFilePath, AgentFilePermissions, AgentTypeInitialPermissions,
    AgentTypeProvisionConfigCreation, AgentTypeProvisionConfigUpdate, ArchiveFilePath,
    ComponentName, ComponentProvisionConfigCreation, InstalledPlugin, PluginComponentSource,
    PluginGrantSource, PluginInstallation, PluginInstallationAction, PluginInstallationSource,
    PluginInstallationUpdate, PluginPriority, PluginUninstallation, ToolDeploymentConfigCreation,
    ToolDeploymentConfigUpdate, ToolProvisionConfigCreation, ToolProvisionConfigUpdate,
};
use golem_common::model::diff::{self, AgentFileDiff, AgentTypeProvisionConfigDiff};
use golem_common::model::tool::ToolName;
use golem_common::model::tool_middleware::{ToolMiddlewareDeploymentMetadata, ToolMiddlewareName};
use golem_common::schema::agent::AgentTypeSchema;
use golem_common::schema::tool::{Tool, ToolMiddleware};
use golem_package::PluginSource;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tokio::fs::File;
use tokio::sync::OnceCell;

mod package;

pub(super) async fn extract_local_component(
    app: &ApplicationContext,
    name: &ComponentName,
    package_bytes: Option<&[u8]>,
) -> anyhow::Result<(
    golem_common::model::agent::ExtractedComponentMetadata,
    Agents,
)> {
    let metadata = match package_bytes {
        Some(bytes) if app.installed_component(name).is_none() => {
            let metadata =
                crate::model::agent::extraction::extract_component_metadata_from_bytes(bytes)
                    .await?;
            app.component_metadata()
                .add_cached_component_metadata(name, metadata)
                .await?
        }
        _ => {
            extract_and_store_component_metadata(
                &BuildContext::new(
                    app,
                    &BuildConfig::new(),
                    &crate::app::build::BuildExecution::default(),
                ),
                name,
            )
            .await?
        }
    };
    let agent_components = metadata
        .agent_types
        .iter()
        .map(|agent| (agent.type_name.clone(), name.clone()))
        .collect();
    let agents = app.application().resolve_agents(&agent_components)?;
    Ok((metadata, agents))
}

fn resolve_ifs_entry(
    file: &app_raw::InitialComponentFile,
    source: &std::path::Path,
) -> anyhow::Result<InitialComponentFile> {
    let source = InitialComponentFileSource::new(&file.source_path, source)
        .map_err(|e| anyhow::anyhow!("Invalid IFS source path '{}': {e}", file.source_path))?;
    Ok(InitialComponentFile {
        source,
        target: CanonicalFilePathWithPermissions {
            path: file.target_path.clone(),
            permissions: file.permissions.unwrap_or(AgentFilePermissions::ReadOnly),
        },
    })
}

pub(super) fn resolve_provision_file(
    file: &crate::model::app::ProvisionFile,
) -> anyhow::Result<InitialComponentFile> {
    resolve_ifs_entry(&file.file, &file.source)
}

#[derive(Debug)]
enum ComponentDiff {
    All,
    Diff { diff: diff::ComponentDiff },
}

impl ComponentDiff {
    pub fn component_config_changed(&self) -> bool {
        matches!(self, Self::All)
            || matches!(self, Self::Diff { diff } if diff.component_config_changed)
    }
    pub fn new(diff: Option<&diff::DiffForHashOf<diff::Component>>) -> anyhow::Result<Self> {
        Ok(match diff {
            None => ComponentDiff::All,
            Some(diff::DiffForHashOf::HashDiff { .. }) => {
                return Err(anyhow!(
                    "Cannot stage component update from a hash-only diff; component details were not loaded"
                ));
            }
            Some(diff::DiffForHashOf::ValueDiff { diff }) => {
                ComponentDiff::Diff { diff: diff.clone() }
            }
        })
    }

    pub fn wasm_changed(&self) -> bool {
        match self {
            ComponentDiff::All => true,
            ComponentDiff::Diff { diff } => diff.wasm_changed,
        }
    }

    pub fn agent_types_changed(&self) -> bool {
        match self {
            ComponentDiff::All => true,
            ComponentDiff::Diff { diff } => {
                diff.wasm_changed || !diff.agent_type_changes.is_empty()
            }
        }
    }

    pub fn provision_config_changed(&self) -> bool {
        match self {
            ComponentDiff::All => true,
            ComponentDiff::Diff { diff } => {
                diff.component_config_changed
                    || !diff.agent_type_provision_config_changes.is_empty()
                    || !diff.tool_deployment_config_changes.is_empty()
                    || !diff.tool_middleware_deployment_config_changes.is_empty()
            }
        }
    }

    pub fn tools_changed(&self) -> bool {
        match self {
            ComponentDiff::All => true,
            ComponentDiff::Diff { diff } => {
                diff.tool_deployment_config_changes
                    .values()
                    .any(|change| match change {
                        diff::BTreeMapDiffValue::Create | diff::BTreeMapDiffValue::Delete => true,
                        diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff {
                            ..
                        }) => true,
                        diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                            diff,
                        }) => diff.definition_changed,
                    })
            }
        }
    }

    /// Whether the installation of a processor component in a middleware must refresh its pinned
    /// revision. An unchanged middleware keeps it. A middleware that changed keeps it when the
    /// diff shows the installed version. A middleware without a value diff refreshes.
    fn middleware_plugin_changed(
        &self,
        middleware: &str,
        installation: &str,
        installed_version: &str,
    ) -> bool {
        let ComponentDiff::Diff { diff } = self else {
            return true;
        };
        match diff
            .tool_middleware_deployment_config_changes
            .get(middleware)
        {
            None => false,
            Some(diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff })) => diff
                .plugins_by_installation_name
                .get(installation)
                .is_none_or(|plugin| plugin.version != installed_version),
            Some(_) => true,
        }
    }

    pub fn tool_middlewares_changed(&self) -> bool {
        match self {
            ComponentDiff::All => true,
            ComponentDiff::Diff { diff } => {
                !diff.tool_middleware_deployment_config_changes.is_empty()
            }
        }
    }

    pub fn changed_agent_types(&self) -> Option<BTreeSet<String>> {
        match self {
            ComponentDiff::All => None,
            ComponentDiff::Diff { diff } => {
                if diff.agent_type_provision_config_changes.is_empty() {
                    Some(BTreeSet::new())
                } else {
                    Some(
                        diff.agent_type_provision_config_changes
                            .keys()
                            .cloned()
                            .collect(),
                    )
                }
            }
        }
    }

    pub fn file_changes_per_agent(&self) -> Vec<(&str, &AgentTypeProvisionConfigDiff)> {
        match self {
            ComponentDiff::All => vec![],
            ComponentDiff::Diff { diff } => {
                diff.agent_type_provision_config_changes
                    .iter()
                    .filter_map(|(name, change)| match change {
                        diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                            diff,
                        }) if !diff.file_changes.is_empty() => Some((name.as_str(), diff)),
                        _ => None,
                    })
                    .collect()
            }
        }
    }

    pub fn changed_tool_names(&self) -> Option<BTreeSet<String>> {
        match self {
            ComponentDiff::All => None,
            ComponentDiff::Diff { diff } => Some(
                diff.tool_deployment_config_changes
                    .keys()
                    .cloned()
                    .collect(),
            ),
        }
    }

    pub fn file_changes_per_tool(&self) -> Vec<(&str, &diff::ToolDeploymentConfigDiff)> {
        match self {
            ComponentDiff::All => Vec::new(),
            ComponentDiff::Diff { diff } => {
                diff.tool_deployment_config_changes
                    .iter()
                    .filter_map(|(name, change)| match change {
                        diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                            diff,
                        }) if !diff.file_changes.is_empty() => Some((name.as_str(), diff)),
                        _ => None,
                    })
                    .collect()
            }
        }
    }
}

pub struct ChangedComponentFiles {
    pub new_or_updated_content: Option<ComponentFilesArchive>,
    pub removed_per_agent: BTreeMap<AgentTypeName, Vec<AgentFilePath>>,
    pub archive_paths_by_source: BTreeMap<String, ArchiveFilePath>,
    /// Files whose only change is permissions — no content re-upload needed.
    pub file_permission_updates_per_agent:
        BTreeMap<AgentTypeName, BTreeMap<AgentFilePath, AgentFilePermissions>>,
    pub removed_per_tool: BTreeMap<ToolName, Vec<AgentFilePath>>,
    pub file_permission_updates_per_tool:
        BTreeMap<ToolName, BTreeMap<AgentFilePath, AgentFilePermissions>>,
    pub removed_per_tool_middleware: BTreeMap<ToolMiddlewareName, Vec<AgentFilePath>>,
    pub file_permission_updates_per_tool_middleware:
        BTreeMap<ToolMiddlewareName, BTreeMap<AgentFilePath, AgentFilePermissions>>,
}

impl ChangedComponentFiles {
    pub async fn open_archive(&self) -> anyhow::Result<Option<File>> {
        match &self.new_or_updated_content {
            Some(files) => Ok(Some(files.open_archive().await?)),
            None => Ok(None),
        }
    }
}

/// Whether the requested installation installs the plugin or processor component that the
/// current installation already installs.
fn installs_same_source(current: &InstalledPlugin, requested: &PluginInstallation) -> bool {
    match &requested.source {
        PluginInstallationSource::Grant(source) => {
            current.environment_plugin_grant_id == Some(source.environment_plugin_grant_id)
        }
        PluginInstallationSource::Component(source) => {
            current.environment_plugin_grant_id.is_none()
                && current.plugin_name == source.component_name.0
        }
    }
}

/// The plugin actions that bring the installations of a tool middleware to the resolved ones.
/// `plugin_changed` tells whether an installation from a processor component refreshes its
/// pinned revision, given the installation name and the installed version. A refresh needs the
/// right to view the processor component, which a change that leaves the processor alone must
/// not need.
fn middleware_plugin_updates(
    current_plugins: &BTreeMap<&str, &InstalledPlugin>,
    resolved_plugins: Vec<PluginInstallation>,
    plugin_changed: impl Fn(&str, &str) -> bool,
) -> Vec<PluginInstallationAction> {
    let mut plugin_updates = Vec::new();
    for (name, current) in current_plugins {
        if !resolved_plugins.iter().any(|plugin| {
            plugin.installation_name == *name && installs_same_source(current, plugin)
        }) {
            plugin_updates.push(PluginInstallationAction::Uninstall(PluginUninstallation {
                installation_name: (*name).to_string(),
            }));
        }
    }
    for plugin in resolved_plugins {
        match current_plugins.get(plugin.installation_name.as_str()) {
            Some(current) if installs_same_source(current, &plugin) => {
                let new_priority = (current.priority != plugin.priority).then_some(plugin.priority);
                let new_parameters =
                    (current.parameters != plugin.parameters).then_some(plugin.parameters);
                let refresh_component =
                    matches!(plugin.source, PluginInstallationSource::Component(_))
                        && plugin_changed(&plugin.installation_name, &current.plugin_version);
                if new_priority.is_some() || new_parameters.is_some() || refresh_component {
                    plugin_updates.push(PluginInstallationAction::Update(
                        PluginInstallationUpdate {
                            installation_name: plugin.installation_name,
                            new_priority,
                            new_parameters,
                            refresh_component,
                        },
                    ));
                }
            }
            _ => plugin_updates.push(PluginInstallationAction::Install(plugin)),
        }
    }
    plugin_updates
}

/// The creation request for the installation at `index` of an installation list, which sets its priority.
pub fn resolve_plugin_installation(
    plugin_grants: &HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>,
    index: usize,
    plugin: &app_raw::PluginInstallation,
) -> anyhow::Result<PluginInstallation> {
    let source = match plugin.source()? {
        PluginSource::Grant {
            account,
            name,
            version,
        } => {
            let grant = PluginGrantKey::resolve(plugin_grants, account, name, version)?
                .ok_or_else(|| {
                    anyhow!(
                        "Plugin {name}/{version} is not available in this environment. \
                         Use 'golem plugin list' to see available plugins, \
                         or grant the plugin to this environment first."
                    )
                })?;
            PluginInstallationSource::Grant(PluginGrantSource {
                environment_plugin_grant_id: grant.id,
            })
        }
        PluginSource::Component(component_name) => {
            PluginInstallationSource::Component(PluginComponentSource {
                component_name: component_name.clone(),
            })
        }
    };
    Ok(PluginInstallation {
        installation_name: plugin.installation_name.clone(),
        source,
        priority: PluginPriority(index as i32),
        parameters: plugin.installation_parameters(),
    })
}

/// The deployment diff entry for the installation at `index` of an installation list.
/// `processor_versions` holds the deployment hash of each component of the application that an
/// installation can name. It covers the whole component, not only its Wasm, so a change of the
/// environment, the files, the configuration or the permissions of a processor component changes
/// the installation too.
pub fn plugin_installation_diff(
    plugin_grants: &HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>,
    processor_versions: &BTreeMap<ComponentName, diff::Hash>,
    index: usize,
    plugin: &app_raw::PluginInstallation,
) -> anyhow::Result<(String, diff::PluginInstallation)> {
    let (name, version, grant_id) = match plugin.source()? {
        PluginSource::Grant {
            account,
            name,
            version,
        } => {
            let grant = PluginGrantKey::resolve(plugin_grants, account, name, version)?
                .ok_or_else(|| anyhow!("Plugin {name}/{version} is not available"))?;
            (name.to_string(), version.to_string(), Some(grant.id.0))
        }
        PluginSource::Component(component_name) => {
            let hash = processor_versions.get(component_name).ok_or_else(|| {
                anyhow!(
                    "Processor component {} of installation {} is not a component of this application",
                    component_name,
                    plugin.installation_name
                )
            })?;
            (component_name.0.clone(), hash.to_string(), None)
        }
    };
    Ok((
        plugin.installation_name.clone(),
        diff::PluginInstallation {
            installation_name: plugin.installation_name.clone(),
            priority: index as i32,
            name,
            version,
            grant_id,
            parameters: plugin.installation_parameters(),
        },
    ))
}

pub struct ComponentStager<'a> {
    file_download_client: reqwest::Client,
    component_deploy_properties: &'a ComponentDeployProperties,
    diff: ComponentDiff,
    plugin_grants: HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>,
    manifest_component_files: OnceCell<Vec<InitialComponentFile>>,
    manifest_files_by_agent: OnceCell<BTreeMap<AgentTypeName, Vec<InitialComponentFile>>>,
    manifest_files_by_tool: OnceCell<BTreeMap<ToolName, Vec<InitialComponentFile>>>,
    manifest_files_by_tool_middleware:
        OnceCell<BTreeMap<ToolMiddlewareName, Vec<InitialComponentFile>>>,
}

impl<'a> ComponentStager<'a> {
    pub fn component_config_changed(&self) -> bool {
        self.diff.component_config_changed()
    }
    pub fn new(
        file_download_client: reqwest::Client,
        component_deploy_properties: &'a ComponentDeployProperties,
        plugin_grants: HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>,
        // NOTE: none means ALL changed (e.g. new component)
        diff: Option<&diff::DiffForHashOf<diff::Component>>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            file_download_client,
            component_deploy_properties,
            diff: ComponentDiff::new(diff)?,
            plugin_grants,
            manifest_component_files: OnceCell::new(),
            manifest_files_by_agent: OnceCell::new(),
            manifest_files_by_tool: OnceCell::new(),
            manifest_files_by_tool_middleware: OnceCell::new(),
        })
    }

    pub async fn open_wasm(&self) -> anyhow::Result<File> {
        Self::open_local_wasm(&self.component_deploy_properties.wasm_path).await
    }

    async fn open_local_wasm(wasm_path: &std::path::Path) -> anyhow::Result<File> {
        File::open(wasm_path).await.with_context(|| {
            anyhow!(
                "Failed to open component output WASM at {}",
                wasm_path.display().to_string().log_color_error_highlight()
            )
        })
    }

    pub async fn open_wasm_if_changed(&self) -> anyhow::Result<Option<File>> {
        let upload_metadata_changed = matches!(&self.diff, ComponentDiff::Diff { diff }
            if diff.package_metadata_changed || diff.oplog_processor_config_changed);
        if self.diff.wasm_changed() || upload_metadata_changed {
            Ok(Some(self.open_wasm().await?))
        } else {
            Ok(None)
        }
    }

    async fn manifest_files_by_agent(
        &self,
    ) -> anyhow::Result<&BTreeMap<AgentTypeName, Vec<InitialComponentFile>>> {
        self.manifest_files_by_agent
            .get_or_try_init(|| async {
                let mut result = BTreeMap::new();

                for (agent_type_name, manifest_config) in
                    &self.component_deploy_properties.agent_type_configs
                {
                    let files = manifest_config
                        .files
                        .iter()
                        .map(resolve_provision_file)
                        .collect::<anyhow::Result<Vec<_>>>()?;

                    result.insert(
                        agent_type_name.clone(),
                        expand_component_files(&files).await?,
                    );
                }

                Ok(result)
            })
            .await
    }

    async fn manifest_files_for_agent(
        &self,
        agent_type_name: &AgentTypeName,
    ) -> anyhow::Result<Vec<InitialComponentFile>> {
        Ok(self
            .manifest_files_by_agent()
            .await?
            .get(agent_type_name)
            .cloned()
            .unwrap_or_default())
    }

    async fn manifest_files_by_tool(
        &self,
    ) -> anyhow::Result<&BTreeMap<ToolName, Vec<InitialComponentFile>>> {
        self.manifest_files_by_tool
            .get_or_try_init(|| async {
                let mut result = BTreeMap::new();
                for (tool_name, manifest_config) in
                    &self.component_deploy_properties.tool_deployment_configs
                {
                    let files = manifest_config
                        .provision
                        .files
                        .iter()
                        .map(resolve_provision_file)
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    result.insert(tool_name.clone(), expand_component_files(&files).await?);
                }
                Ok(result)
            })
            .await
    }

    async fn manifest_files_for_tool(
        &self,
        tool_name: &ToolName,
    ) -> anyhow::Result<Vec<InitialComponentFile>> {
        Ok(self
            .manifest_files_by_tool()
            .await?
            .get(tool_name)
            .cloned()
            .unwrap_or_default())
    }

    async fn manifest_component_files(&self) -> anyhow::Result<&Vec<InitialComponentFile>> {
        self.manifest_component_files
            .get_or_try_init(|| async {
                expand_component_files(&self.component_deploy_properties.component_files).await
            })
            .await
    }

    async fn manifest_files_by_tool_middleware(
        &self,
    ) -> anyhow::Result<&BTreeMap<ToolMiddlewareName, Vec<InitialComponentFile>>> {
        self.manifest_files_by_tool_middleware
            .get_or_try_init(|| async {
                let mut result = BTreeMap::new();
                for (name, config) in &self
                    .component_deploy_properties
                    .tool_middleware_provision_configs
                {
                    let files = config
                        .files
                        .iter()
                        .map(resolve_provision_file)
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    result.insert(name.clone(), expand_component_files(&files).await?);
                }
                Ok(result)
            })
            .await
    }

    async fn all_manifest_files(&self) -> anyhow::Result<Vec<InitialComponentFile>> {
        let mut files = self.manifest_component_files().await?.clone();
        files.extend(
            self.manifest_files_by_agent()
                .await?
                .values()
                .flatten()
                .cloned(),
        );
        files.extend(
            self.manifest_files_by_tool()
                .await?
                .values()
                .flatten()
                .cloned(),
        );
        files.extend(
            self.manifest_files_by_tool_middleware()
                .await?
                .values()
                .flatten()
                .cloned(),
        );
        Ok(files)
    }

    pub async fn component_provision_config(
        &self,
        changed_files: Option<&ChangedComponentFiles>,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
    ) -> anyhow::Result<ComponentProvisionConfigCreation> {
        let archive_paths = match changed_files {
            None => {
                let all_files = self.all_manifest_files().await?;
                resolve_archive_paths_for_sources(
                    all_files.iter().map(|file| file.source.as_url().clone()),
                )?
            }
            Some(changed_files) => changed_files.archive_paths_by_source.clone(),
        };
        let files = resolve_archive_files(
            self.manifest_component_files().await?,
            &archive_paths,
            "component manifest",
        )?;
        Ok(ComponentProvisionConfigCreation {
            initial_permissions: resolve_component_initial_permission(
                self.component_deploy_properties
                    .component_initial_card
                    .clone(),
                &self.component_deploy_properties.component_files,
                &component_initial_permission_recipient_context(environment, component_name),
            ),
            env: self.component_deploy_properties.component_env.clone(),
            plugin_installations: self
                .resolve_plugins(&self.component_deploy_properties.component_plugins)?,
            files,
        })
    }

    async fn changed_agent_manifest_files(&self) -> anyhow::Result<Vec<InitialComponentFile>> {
        if matches!(self.diff, ComponentDiff::All) {
            return Ok(self
                .manifest_files_by_agent()
                .await?
                .values()
                .flatten()
                .cloned()
                .collect());
        }

        let mut result = Vec::new();
        if let Some(changed) = self.diff.changed_agent_types()
            && !changed.is_empty()
        {
            for (agent_type_name, _) in self
                .component_deploy_properties
                .agent_type_configs
                .iter()
                .filter(|(name, _)| changed.contains(name.0.as_str()))
            {
                let Some(agent_change) = self.agent_change(agent_type_name) else {
                    continue;
                };

                match agent_change {
                    diff::BTreeMapDiffValue::Create => {
                        result.extend(self.manifest_files_for_agent(agent_type_name).await?);
                    }
                    diff::BTreeMapDiffValue::Delete => {}
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff { .. }) => {
                        return Err(anyhow!(
                            "Cannot determine changed file contents for agent type {} from a hash-only provision config diff; component details were not loaded",
                            agent_type_name.0.log_color_highlight()
                        ));
                    }
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff }) => {
                        let content_changed_paths = content_changed_file_paths(diff);
                        if content_changed_paths.is_empty() {
                            continue;
                        }

                        result.extend(
                            self.manifest_files_for_agent(agent_type_name)
                                .await?
                                .into_iter()
                                .filter(|file| {
                                    content_changed_paths.contains(file.target.path.as_abs_str())
                                }),
                        );
                    }
                }
            }
        }

        Ok(result)
    }

    pub async fn upload_size(
        &self,
        file_sizes: &BTreeMap<String, u64>,
    ) -> anyhow::Result<Option<ComponentUploadSize>> {
        let wasm = self.open_wasm_if_changed().await?;
        let files = self.changed_manifest_files().await?;
        if wasm.is_none() && files.is_empty() {
            return Ok(None);
        }

        let wasm_bytes = match wasm {
            Some(wasm) => wasm.metadata().await?.len(),
            None => 0,
        };
        let sources = files
            .into_iter()
            .map(|file| file.source.into_url())
            .collect::<BTreeSet<_>>();
        let mut file_bytes = 0;
        for source in sources {
            let key = if source.scheme() == "file" {
                let path = source
                    .to_file_path()
                    .map_err(|_| anyhow!("Invalid local initial-file URL: {source}"))?;
                url::Url::from_file_path(&path).map_err(|_| {
                    anyhow!(
                        "Failed to convert local IFS file path to URL: {}",
                        path.display()
                    )
                })?
            } else {
                source.clone()
            };
            file_bytes += file_sizes
                .get(key.as_str())
                .ok_or_else(|| anyhow!("Missing hashed file size for source {source}"))?;
        }
        Ok(Some(ComponentUploadSize {
            wasm_bytes,
            file_bytes,
        }))
    }

    async fn changed_manifest_files(&self) -> anyhow::Result<Vec<InitialComponentFile>> {
        if matches!(self.diff, ComponentDiff::All) {
            return self.all_manifest_files().await;
        }

        let mut result = Vec::new();
        if self.diff.component_config_changed() {
            result.extend(self.manifest_component_files().await?.clone());
        }
        result.extend(self.changed_agent_manifest_files().await?);

        if let Some(changed_tools) = self.diff.changed_tool_names() {
            for raw_name in changed_tools {
                let tool_name =
                    ToolName::try_from(raw_name.as_str()).map_err(anyhow::Error::msg)?;
                let Some(tool_change) = self.tool_change(&tool_name) else {
                    continue;
                };
                match tool_change {
                    diff::BTreeMapDiffValue::Create => {
                        result.extend(self.manifest_files_for_tool(&tool_name).await?);
                    }
                    diff::BTreeMapDiffValue::Delete => {}
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff { .. }) => {
                        return Err(anyhow!(
                            "Cannot determine changed file contents for tool {} from a hash-only deployment config diff; component details were not loaded",
                            tool_name.as_str().log_color_highlight()
                        ));
                    }
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff }) => {
                        let content_changed_paths = content_changed_tool_file_paths(diff);
                        result.extend(
                            self.manifest_files_for_tool(&tool_name)
                                .await?
                                .into_iter()
                                .filter(|file| {
                                    content_changed_paths.contains(file.target.path.as_abs_str())
                                }),
                        );
                    }
                }
            }
        }

        if self.diff.tool_middlewares_changed() {
            result.extend(
                self.manifest_files_by_tool_middleware()
                    .await?
                    .values()
                    .flatten()
                    .cloned(),
            );
        }

        Ok(result)
    }

    pub async fn all_files(&self) -> anyhow::Result<Option<ComponentFilesArchive>> {
        let files = self.all_manifest_files().await?;
        if files.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            IfsFileManager::new(self.file_download_client.clone())
                .build_files_archive(&files)
                .await?,
        ))
    }

    pub async fn changed_files(
        &self,
        current_tool_middlewares: &BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>,
    ) -> anyhow::Result<ChangedComponentFiles> {
        if !self.diff.provision_config_changed() {
            return Ok(ChangedComponentFiles {
                new_or_updated_content: None,
                removed_per_agent: BTreeMap::new(),
                archive_paths_by_source: BTreeMap::new(),
                file_permission_updates_per_agent: BTreeMap::new(),
                removed_per_tool: BTreeMap::new(),
                file_permission_updates_per_tool: BTreeMap::new(),
                removed_per_tool_middleware: BTreeMap::new(),
                file_permission_updates_per_tool_middleware: BTreeMap::new(),
            });
        }

        let files_to_archive = self.changed_manifest_files().await?;
        let archive_paths_by_source = resolve_archive_paths_for_sources(
            files_to_archive
                .iter()
                .map(|file| file.source.as_url().clone()),
        )?;
        let new_or_updated_content = if files_to_archive.is_empty() {
            None
        } else {
            Some(
                IfsFileManager::new(self.file_download_client.clone())
                    .build_files_archive(&files_to_archive)
                    .await?,
            )
        };

        // Compute removed files per agent type from the fine-grained diff
        let mut removed_per_agent = BTreeMap::new();
        for (agent_type_str, agent_diff) in self.diff.file_changes_per_agent() {
            let removed: Vec<AgentFilePath> = agent_diff
                .file_changes
                .iter()
                .filter_map(|(path, change)| {
                    if matches!(change, diff::BTreeMapDiffValue::Delete) {
                        AgentFilePath::from_abs_str(path).ok()
                    } else {
                        None
                    }
                })
                .collect();
            if !removed.is_empty() {
                removed_per_agent.insert(
                    golem_common::model::agent::AgentTypeName(agent_type_str.to_string()),
                    removed,
                );
            }
        }

        let mut removed_per_tool = BTreeMap::new();
        for (tool_name, tool_diff) in self.diff.file_changes_per_tool() {
            let removed = tool_diff
                .file_changes
                .iter()
                .filter_map(|(path, change)| {
                    matches!(change, diff::BTreeMapDiffValue::Delete)
                        .then(|| AgentFilePath::from_abs_str(path).ok())
                        .flatten()
                })
                .collect::<Vec<_>>();
            if !removed.is_empty() {
                removed_per_tool.insert(
                    ToolName::try_from(tool_name).map_err(anyhow::Error::msg)?,
                    removed,
                );
            }
        }

        // Compute permissions-only updates per agent type
        let mut file_permission_updates_per_agent = BTreeMap::new();
        for (agent_type_str, agent_diff) in self.diff.file_changes_per_agent() {
            let agent_id = golem_common::model::agent::AgentTypeName(agent_type_str.to_string());
            let manifest_files = match self
                .component_deploy_properties
                .agent_type_configs
                .get(&agent_id)
            {
                Some(_) => self.manifest_files_for_agent(&agent_id).await?,
                None => Vec::new(),
            };
            let manifest_files: std::collections::HashMap<_, _> = manifest_files
                .iter()
                .map(|f| (f.target.path.as_abs_str(), f))
                .collect();

            let mut perm_updates: BTreeMap<AgentFilePath, AgentFilePermissions> = BTreeMap::new();
            for (path, change) in &agent_diff.file_changes {
                if let diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                    diff:
                        AgentFileDiff {
                            content_changed: false,
                            permissions_changed: true,
                        },
                }) = change
                    && let Ok(file_path) = AgentFilePath::from_abs_str(path)
                {
                    // Look up the new permissions from the manifest
                    let new_perms = manifest_files
                        .get(path.as_str())
                        .map(|f| f.target.permissions)
                        .unwrap_or(AgentFilePermissions::ReadOnly);
                    perm_updates.insert(file_path, new_perms);
                }
            }
            if !perm_updates.is_empty() {
                file_permission_updates_per_agent.insert(agent_id, perm_updates);
            }
        }

        let mut file_permission_updates_per_tool = BTreeMap::new();
        for (raw_tool_name, tool_diff) in self.diff.file_changes_per_tool() {
            let tool_name = ToolName::try_from(raw_tool_name).map_err(anyhow::Error::msg)?;
            let manifest_files = self.manifest_files_for_tool(&tool_name).await?;
            let manifest_files = manifest_files
                .iter()
                .map(|file| (file.target.path.as_abs_str(), file))
                .collect::<HashMap<_, _>>();
            let mut permission_updates = BTreeMap::new();
            for (path, change) in &tool_diff.file_changes {
                if let diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                    diff:
                        AgentFileDiff {
                            content_changed: false,
                            permissions_changed: true,
                        },
                }) = change
                    && let Ok(file_path) = AgentFilePath::from_abs_str(path)
                {
                    let permissions = manifest_files
                        .get(path.as_str())
                        .map(|file| file.target.permissions)
                        .unwrap_or(AgentFilePermissions::ReadOnly);
                    permission_updates.insert(file_path, permissions);
                }
            }
            if !permission_updates.is_empty() {
                file_permission_updates_per_tool.insert(tool_name, permission_updates);
            }
        }

        let mut removed_per_tool_middleware = BTreeMap::new();
        let mut file_permission_updates_per_tool_middleware = BTreeMap::new();
        if self.diff.tool_middlewares_changed() {
            for (name, current) in current_tool_middlewares {
                let local_files = self
                    .manifest_files_by_tool_middleware()
                    .await?
                    .get(name)
                    .cloned()
                    .unwrap_or_default();
                let local_by_path = local_files
                    .iter()
                    .map(|file| (file.target.path.as_abs_str(), file))
                    .collect::<HashMap<_, _>>();
                let removed = current
                    .provision
                    .files
                    .iter()
                    .filter(|file| !local_by_path.contains_key(file.path.as_abs_str()))
                    .map(|file| file.path.clone())
                    .collect::<Vec<_>>();
                if !removed.is_empty() {
                    removed_per_tool_middleware.insert(name.clone(), removed);
                }
                let permission_updates = current
                    .provision
                    .files
                    .iter()
                    .filter_map(|existing| {
                        local_by_path
                            .get(existing.path.as_abs_str())
                            .filter(|file| file.target.permissions != existing.permissions)
                            .map(|file| (existing.path.clone(), file.target.permissions))
                    })
                    .collect::<BTreeMap<_, _>>();
                if !permission_updates.is_empty() {
                    file_permission_updates_per_tool_middleware
                        .insert(name.clone(), permission_updates);
                }
            }
        }

        Ok(ChangedComponentFiles {
            new_or_updated_content,
            removed_per_agent,
            archive_paths_by_source,
            file_permission_updates_per_agent,
            removed_per_tool,
            file_permission_updates_per_tool,
            removed_per_tool_middleware,
            file_permission_updates_per_tool_middleware,
        })
    }

    pub fn agent_types(&self) -> &Vec<AgentTypeSchema> {
        &self.component_deploy_properties.agent_types
    }

    pub fn agent_types_if_changed(&self) -> Option<&Vec<AgentTypeSchema>> {
        if self.diff.agent_types_changed() {
            Some(self.agent_types())
        } else {
            None
        }
    }

    pub fn tools(&self) -> &Vec<Tool> {
        &self.component_deploy_properties.tools
    }

    pub fn tools_if_changed(&self) -> Option<&Vec<Tool>> {
        if self.diff.tools_changed() {
            Some(self.tools())
        } else {
            None
        }
    }

    pub fn tool_middlewares(&self) -> &Vec<ToolMiddleware> {
        &self.component_deploy_properties.tool_middlewares
    }

    pub fn tool_middlewares_if_changed(&self) -> Option<&Vec<ToolMiddleware>> {
        self.diff
            .tool_middlewares_changed()
            .then(|| self.tool_middlewares())
    }

    pub async fn tool_middleware_provision_configs(
        &self,
    ) -> anyhow::Result<BTreeMap<ToolMiddlewareName, ToolProvisionConfigCreation>> {
        let all_files = self.all_manifest_files().await?;
        let archive_paths = resolve_archive_paths_for_sources(
            all_files.iter().map(|file| file.source.as_url().clone()),
        )?;
        let mut result = BTreeMap::new();
        for (name, config) in &self
            .component_deploy_properties
            .tool_middleware_provision_configs
        {
            result.insert(
                name.clone(),
                ToolProvisionConfigCreation {
                    config: config.config.clone(),
                    env: config.env.clone(),
                    plugin_installations: self.resolve_plugins(&config.plugins)?,
                    files: self
                        .resolve_archive_files_for_tool_middleware(name, &archive_paths)
                        .await?,
                },
            );
        }
        Ok(result)
    }

    pub async fn tool_middleware_provision_config_updates_if_changed(
        &self,
        changed_files: &ChangedComponentFiles,
        current: &BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>,
    ) -> anyhow::Result<Option<BTreeMap<ToolMiddlewareName, ToolProvisionConfigUpdate>>> {
        if !self.diff.tool_middlewares_changed() {
            return Ok(None);
        }
        let mut result = BTreeMap::new();
        for (name, config) in &self
            .component_deploy_properties
            .tool_middleware_provision_configs
        {
            let current_provision = current.get(name).map(|metadata| &metadata.provision);
            let resolved_plugins = self.resolve_plugins(&config.plugins)?;
            let current_plugins = current_provision
                .into_iter()
                .flat_map(|provision| &provision.plugins)
                .map(|plugin| (plugin.installation_name.as_str(), plugin))
                .collect::<BTreeMap<_, _>>();
            let plugin_updates = middleware_plugin_updates(
                &current_plugins,
                resolved_plugins,
                |installation, installed_version| {
                    self.diff.middleware_plugin_changed(
                        name.as_str(),
                        installation,
                        installed_version,
                    )
                },
            );
            let files_to_remove = changed_files
                .removed_per_tool_middleware
                .get(name)
                .cloned()
                .unwrap_or_default();
            let file_permission_updates = changed_files
                .file_permission_updates_per_tool_middleware
                .get(name)
                .cloned()
                .unwrap_or_default();
            result.insert(
                name.clone(),
                ToolProvisionConfigUpdate {
                    config: Some(config.config.clone()),
                    env: Some(config.env.clone()),
                    plugin_updates,
                    files_to_add_or_update: self
                        .resolve_archive_files_for_tool_middleware(
                            name,
                            &changed_files.archive_paths_by_source,
                        )
                        .await?,
                    files_to_remove,
                    file_permission_updates,
                },
            );
        }
        Ok(Some(result))
    }

    pub async fn tool_deployment_configs(
        &self,
    ) -> anyhow::Result<BTreeMap<ToolName, ToolDeploymentConfigCreation>> {
        let all_files = self.all_manifest_files().await?;
        let archive_paths_by_source = resolve_archive_paths_for_sources(
            all_files.iter().map(|file| file.source.as_url().clone()),
        )?;
        let mut result = BTreeMap::new();
        for (tool_name, manifest_config) in
            &self.component_deploy_properties.tool_deployment_configs
        {
            result.insert(
                tool_name.clone(),
                ToolDeploymentConfigCreation {
                    tool: manifest_config.tool.clone(),
                    provision: ToolProvisionConfigCreation {
                        config: manifest_config.provision.config.clone(),
                        env: manifest_config.provision.env.clone(),
                        plugin_installations: self
                            .resolve_plugins(&manifest_config.provision.plugins)?,
                        files: self
                            .resolve_archive_files_for_tool(tool_name, &archive_paths_by_source)
                            .await?,
                    },
                    binding: manifest_config.binding.clone(),
                    initial_permissions: manifest_config.initial_permissions.clone(),
                    components: manifest_config.components.clone(),
                    agents: manifest_config.agents.clone(),
                },
            );
        }
        Ok(result)
    }

    pub async fn tool_deployment_config_updates_if_changed(
        &self,
        changed_files: &ChangedComponentFiles,
    ) -> anyhow::Result<Option<BTreeMap<ToolName, ToolDeploymentConfigUpdate>>> {
        let Some(changed_tool_names) = self.diff.changed_tool_names() else {
            return Err(anyhow!("Tool update diff is unavailable"));
        };
        if changed_tool_names.is_empty() {
            return Ok(None);
        }

        let mut result = BTreeMap::new();
        for (tool_name, manifest_config) in
            &self.component_deploy_properties.tool_deployment_configs
        {
            let Some(change) = self.tool_change(tool_name) else {
                result.insert(
                    tool_name.clone(),
                    ToolDeploymentConfigUpdate {
                        tool: None,
                        provision: None,
                        binding: None,
                        initial_permissions: None,
                        components: None,
                        agents: None,
                    },
                );
                continue;
            };
            let resolved_plugins = self.resolve_plugins(&manifest_config.provision.plugins)?;
            let archive_files = self
                .resolve_archive_files_for_tool(tool_name, &changed_files.archive_paths_by_source)
                .await?;

            let plugin_updates = match change {
                diff::BTreeMapDiffValue::Create => resolved_plugins
                    .iter()
                    .cloned()
                    .map(PluginInstallationAction::Install)
                    .collect(),
                diff::BTreeMapDiffValue::Delete => continue,
                diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff { .. }) => {
                    return Err(anyhow!(
                        "Cannot stage tool {} from a hash-only deployment config diff; component details were not loaded",
                        tool_name.as_str().log_color_highlight()
                    ));
                }
                diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff }) => {
                    Self::plugin_updates_for_change(
                        tool_name.as_str(),
                        &diff.plugin_changes,
                        &resolved_plugins,
                    )?
                }
            };

            result.insert(
                tool_name.clone(),
                ToolDeploymentConfigUpdate {
                    tool: Some(manifest_config.tool.clone()),
                    provision: Some(ToolProvisionConfigUpdate {
                        config: Some(manifest_config.provision.config.clone()),
                        env: Some(manifest_config.provision.env.clone()),
                        plugin_updates,
                        files_to_add_or_update: self
                            .files_to_add_or_update_for_tool(tool_name, archive_files)?,
                        files_to_remove: changed_files
                            .removed_per_tool
                            .get(tool_name)
                            .cloned()
                            .unwrap_or_default(),
                        file_permission_updates: changed_files
                            .file_permission_updates_per_tool
                            .get(tool_name)
                            .cloned()
                            .unwrap_or_default(),
                    }),
                    binding: Some(manifest_config.binding.clone()),
                    initial_permissions: Some(manifest_config.initial_permissions.clone()),
                    components: Some(manifest_config.components.clone()),
                    agents: Some(manifest_config.agents.clone()),
                },
            );
        }

        Ok(Some(result))
    }

    fn resolve_plugins_for(
        &self,
        manifest_config: &AgentTypeManifestProvisionConfig,
    ) -> anyhow::Result<Vec<PluginInstallation>> {
        self.resolve_plugins(&manifest_config.plugins)
    }

    fn resolve_plugins(
        &self,
        plugins: &[app_raw::PluginInstallation],
    ) -> anyhow::Result<Vec<PluginInstallation>> {
        plugins
            .iter()
            .enumerate()
            .map(|(idx, plugin)| resolve_plugin_installation(&self.plugin_grants, idx, plugin))
            .collect()
    }

    async fn resolve_archive_files_for_agent(
        &self,
        agent_type_name: &AgentTypeName,
        archive_paths_by_source: &BTreeMap<String, ArchiveFilePath>,
    ) -> anyhow::Result<BTreeMap<ArchiveFilePath, AgentFileOptions>> {
        let mut archive_files = BTreeMap::new();

        for resolved in self.manifest_files_for_agent(agent_type_name).await? {
            let source = resolved.source.as_url().as_str().to_string();
            let Some(archive_path) = archive_paths_by_source.get(&source) else {
                continue;
            };

            let options = AgentFileOptions {
                target_path: AgentFilePath(resolved.target.path.clone()),
                permissions: resolved.target.permissions,
            };

            if let Some(existing) = archive_files.insert(archive_path.clone(), options.clone())
                && existing != options
            {
                return Err(anyhow!(
                    "Found conflicting archive mapping for source {} in agent manifest",
                    archive_path
                ));
            }
        }

        Ok(archive_files)
    }

    async fn resolve_archive_files_for_tool(
        &self,
        tool_name: &ToolName,
        archive_paths_by_source: &BTreeMap<String, ArchiveFilePath>,
    ) -> anyhow::Result<BTreeMap<ArchiveFilePath, AgentFileOptions>> {
        let mut archive_files = BTreeMap::new();
        for resolved in self.manifest_files_for_tool(tool_name).await? {
            let source = resolved.source.as_url().as_str().to_string();
            let Some(archive_path) = archive_paths_by_source.get(&source) else {
                continue;
            };
            let options = AgentFileOptions {
                target_path: AgentFilePath(resolved.target.path.clone()),
                permissions: resolved.target.permissions,
            };
            if let Some(existing) = archive_files.insert(archive_path.clone(), options.clone())
                && existing != options
            {
                return Err(anyhow!(
                    "Found conflicting archive mapping for source {} in tool {} manifest",
                    archive_path,
                    tool_name.as_str().log_color_highlight()
                ));
            }
        }
        Ok(archive_files)
    }

    async fn resolve_archive_files_for_tool_middleware(
        &self,
        name: &ToolMiddlewareName,
        archive_paths_by_source: &BTreeMap<String, ArchiveFilePath>,
    ) -> anyhow::Result<BTreeMap<ArchiveFilePath, AgentFileOptions>> {
        let mut archive_files = BTreeMap::new();
        let files = self
            .manifest_files_by_tool_middleware()
            .await?
            .get(name)
            .cloned()
            .unwrap_or_default();
        for resolved in files {
            let source = resolved.source.as_url().as_str().to_string();
            let Some(archive_path) = archive_paths_by_source.get(&source) else {
                continue;
            };
            let options = AgentFileOptions {
                target_path: AgentFilePath(resolved.target.path.clone()),
                permissions: resolved.target.permissions,
            };
            if let Some(existing) = archive_files.insert(archive_path.clone(), options.clone())
                && existing != options
            {
                return Err(anyhow!(
                    "Found conflicting archive mapping for source {} in tool middleware {} manifest",
                    archive_path,
                    name
                ));
            }
        }
        Ok(archive_files)
    }

    fn files_to_add_or_update_for_agent(
        &self,
        agent_type_name: &AgentTypeName,
        files: BTreeMap<ArchiveFilePath, AgentFileOptions>,
    ) -> anyhow::Result<BTreeMap<ArchiveFilePath, AgentFileOptions>> {
        match &self.diff {
            ComponentDiff::All => Ok(files),
            ComponentDiff::Diff { diff } => {
                let Some(agent_change) = diff
                    .agent_type_provision_config_changes
                    .get(agent_type_name.0.as_str())
                else {
                    return Ok(BTreeMap::new());
                };

                match agent_change {
                    diff::BTreeMapDiffValue::Create => Ok(files),
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff { .. }) => {
                        Err(anyhow!(
                            "Cannot determine files to add or update for agent type {} from a hash-only provision config diff; component details were not loaded",
                            agent_type_name.0.log_color_highlight()
                        ))
                    }
                    diff::BTreeMapDiffValue::Delete => Ok(BTreeMap::new()),
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff }) => {
                        let changed_content_paths = content_changed_file_paths(diff);

                        if changed_content_paths.is_empty() {
                            Ok(BTreeMap::new())
                        } else {
                            Ok(files
                                .into_iter()
                                .filter(|(_, options)| {
                                    changed_content_paths.contains(options.target_path.as_abs_str())
                                })
                                .collect())
                        }
                    }
                }
            }
        }
    }

    fn files_to_add_or_update_for_tool(
        &self,
        tool_name: &ToolName,
        files: BTreeMap<ArchiveFilePath, AgentFileOptions>,
    ) -> anyhow::Result<BTreeMap<ArchiveFilePath, AgentFileOptions>> {
        match &self.diff {
            ComponentDiff::All => Ok(files),
            ComponentDiff::Diff { diff } => {
                let Some(tool_change) = diff.tool_deployment_config_changes.get(tool_name.as_str())
                else {
                    return Ok(BTreeMap::new());
                };
                match tool_change {
                    diff::BTreeMapDiffValue::Create => Ok(files),
                    diff::BTreeMapDiffValue::Delete => Ok(BTreeMap::new()),
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff { .. }) => {
                        Err(anyhow!(
                            "Cannot determine files to add or update for tool {} from a hash-only deployment config diff; component details were not loaded",
                            tool_name.as_str().log_color_highlight()
                        ))
                    }
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff }) => {
                        let changed_content_paths = content_changed_tool_file_paths(diff);
                        Ok(files
                            .into_iter()
                            .filter(|(_, options)| {
                                changed_content_paths.contains(options.target_path.as_abs_str())
                            })
                            .collect())
                    }
                }
            }
        }
    }

    pub async fn agent_type_provision_configs(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
    ) -> anyhow::Result<BTreeMap<AgentTypeName, AgentTypeProvisionConfigCreation>> {
        let all_files = self.all_manifest_files().await?;
        let archive_paths_by_source =
            resolve_archive_paths_for_sources(all_files.iter().map(|f| f.source.as_url().clone()))?;
        let mut result = BTreeMap::new();
        for (agent_type_name, manifest_config) in
            &self.component_deploy_properties.agent_type_configs
        {
            let resolved_plugins = self.resolve_plugins_for(manifest_config)?;
            let initial_permission = self.normalize_initial_permission(
                environment,
                component_name,
                agent_type_name,
                manifest_config,
            )?;
            let mut creation = manifest_config
                .to_provision_config_creation(resolved_plugins, initial_permission)?;
            creation.files = self
                .resolve_archive_files_for_agent(agent_type_name, &archive_paths_by_source)
                .await?;
            result.insert(agent_type_name.clone(), creation);
        }

        Ok(result)
    }

    pub async fn agent_type_provision_config_updates(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
        changed_files: &ChangedComponentFiles,
    ) -> anyhow::Result<Option<BTreeMap<AgentTypeName, AgentTypeProvisionConfigUpdate>>> {
        let changed = match self.diff.changed_agent_types() {
            None => {
                // All changed — return updates for all agent types
                let mut result = BTreeMap::new();
                for (name, manifest_config) in &self.component_deploy_properties.agent_type_configs
                {
                    let resolved_plugins = self.resolve_plugins_for(manifest_config)?;
                    let initial_permission = self.normalize_initial_permission(
                        environment,
                        component_name,
                        name,
                        manifest_config,
                    )?;
                    let mut creation = manifest_config
                        .to_provision_config_creation(resolved_plugins, initial_permission)?;
                    creation.files = self
                        .resolve_archive_files_for_agent(
                            name,
                            &changed_files.archive_paths_by_source,
                        )
                        .await?;
                    let files_to_remove = changed_files
                        .removed_per_agent
                        .get(name)
                        .cloned()
                        .unwrap_or_default();
                    let file_permission_updates = changed_files
                        .file_permission_updates_per_agent
                        .get(name)
                        .cloned()
                        .unwrap_or_default();
                    result.insert(
                        name.clone(),
                        AgentTypeProvisionConfigUpdate {
                            initial_permissions: Some(creation.initial_permissions),
                            env: Some(creation.env),
                            config: Some(creation.config),
                            files_to_add_or_update: self
                                .files_to_add_or_update_for_agent(name, creation.files)?,
                            files_to_remove,
                            file_permission_updates,
                            plugin_updates: creation
                                .plugin_installations
                                .into_iter()
                                .map(PluginInstallationAction::Install)
                                .collect(),
                        },
                    );
                }
                return Ok(Some(result));
            }
            Some(changed) if changed.is_empty() => return Ok(None),
            Some(changed) => changed,
        };

        // Only update agent types that changed
        let mut result = BTreeMap::new();
        for (name, manifest_config) in self
            .component_deploy_properties
            .agent_type_configs
            .iter()
            .filter(|(name, _)| changed.contains(name.0.as_str()))
        {
            let resolved_plugins = self.resolve_plugins_for(manifest_config)?;
            let initial_permission = self.normalize_initial_permission(
                environment,
                component_name,
                name,
                manifest_config,
            )?;
            let mut creation = manifest_config
                .to_provision_config_creation(resolved_plugins, initial_permission)?;
            creation.files = self
                .resolve_archive_files_for_agent(name, &changed_files.archive_paths_by_source)
                .await?;

            let plugin_updates =
                self.plugin_updates_for_agent(name, &creation.plugin_installations)?;

            let files_to_remove = changed_files
                .removed_per_agent
                .get(name)
                .cloned()
                .unwrap_or_default();
            let file_permission_updates = changed_files
                .file_permission_updates_per_agent
                .get(name)
                .cloned()
                .unwrap_or_default();
            result.insert(
                name.clone(),
                AgentTypeProvisionConfigUpdate {
                    initial_permissions: self
                        .initial_permission_update_for(name, creation.initial_permissions)?,
                    env: Some(creation.env),
                    config: Some(creation.config),
                    files_to_add_or_update: self
                        .files_to_add_or_update_for_agent(name, creation.files)?,
                    files_to_remove,
                    file_permission_updates,
                    plugin_updates,
                },
            );
        }

        Ok(Some(result))
    }

    fn normalize_initial_permission(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
        agent_type_name: &AgentTypeName,
        manifest_config: &AgentTypeManifestProvisionConfig,
    ) -> anyhow::Result<AgentTypeInitialPermissions> {
        let context =
            initial_permission_recipient_context(environment, component_name, agent_type_name);
        Ok(manifest_config.to_initial_permission(&context))
    }

    fn initial_permission_update_for(
        &self,
        name: &AgentTypeName,
        initial_permissions: AgentTypeInitialPermissions,
    ) -> anyhow::Result<Option<AgentTypeInitialPermissions>> {
        match &self.diff {
            ComponentDiff::All => Ok(Some(initial_permissions)),
            ComponentDiff::Diff { diff } => {
                match diff
                    .agent_type_provision_config_changes
                    .get(name.0.as_str())
                {
                    Some(diff::BTreeMapDiffValue::Create) => Ok(Some(initial_permissions)),
                    Some(diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff {
                        ..
                    })) => Err(anyhow!(
                        "Cannot determine initial permission update for agent type {} from a hash-only provision config diff; component details were not loaded",
                        name.0.log_color_highlight()
                    )),
                    Some(diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                        diff,
                    })) if diff.initial_permission_changed => Ok(Some(initial_permissions)),
                    _ => Ok(None),
                }
            }
        }
    }

    fn agent_change(
        &self,
        agent_type_name: &AgentTypeName,
    ) -> Option<&diff::BTreeMapDiffValue<diff::DiffForHashOf<diff::AgentTypeProvisionConfig>>> {
        match &self.diff {
            ComponentDiff::All => None,
            ComponentDiff::Diff { diff } => diff
                .agent_type_provision_config_changes
                .get(agent_type_name.0.as_str()),
        }
    }

    fn tool_change(
        &self,
        tool_name: &ToolName,
    ) -> Option<&diff::BTreeMapDiffValue<diff::DiffForHashOf<diff::ToolDeploymentConfig>>> {
        match &self.diff {
            ComponentDiff::All => None,
            ComponentDiff::Diff { diff } => {
                diff.tool_deployment_config_changes.get(tool_name.as_str())
            }
        }
    }

    fn plugin_updates_for_change(
        owner_name: &str,
        plugin_changes: &diff::BTreeMapDiff<String, diff::PluginInstallation>,
        plugin_installations: &[PluginInstallation],
    ) -> anyhow::Result<Vec<PluginInstallationAction>> {
        let mut updates = Vec::new();
        for (name, change) in plugin_changes.iter() {
            let uninstall = || {
                PluginInstallationAction::Uninstall(PluginUninstallation {
                    installation_name: name.clone(),
                })
            };
            if matches!(change, diff::BTreeMapDiffValue::Delete) {
                updates.push(uninstall());
                continue;
            }
            let plugin = plugin_installations
                .iter()
                .find(|plugin| &plugin.installation_name == name)
                .ok_or_else(|| {
                    anyhow!("Missing resolved plugin installation {name} for {owner_name}")
                })?;
            if let diff::BTreeMapDiffValue::Update(diff) = change {
                if !diff.source_changed {
                    updates.push(PluginInstallationAction::Update(PluginInstallationUpdate {
                        installation_name: name.clone(),
                        new_priority: diff.priority_changed.then_some(plugin.priority),
                        new_parameters: diff.parameters_changed.then(|| plugin.parameters.clone()),
                        refresh_component: diff.version_changed,
                    }));
                    continue;
                }
                updates.push(uninstall());
            }
            updates.push(PluginInstallationAction::Install(plugin.clone()));
        }
        Ok(updates)
    }

    fn plugin_updates_for_agent(
        &self,
        name: &AgentTypeName,
        plugin_installations: &[PluginInstallation],
    ) -> anyhow::Result<Vec<PluginInstallationAction>> {
        Self::plugin_updates_for_agent_change(name, self.agent_change(name), plugin_installations)
    }

    fn plugin_updates_for_agent_change(
        name: &AgentTypeName,
        agent_change: Option<
            &diff::BTreeMapDiffValue<diff::DiffForHashOf<diff::AgentTypeProvisionConfig>>,
        >,
        plugin_installations: &[PluginInstallation],
    ) -> anyhow::Result<Vec<PluginInstallationAction>> {
        let Some(agent_change) = agent_change else {
            return Ok(Vec::new());
        };

        match agent_change {
            diff::BTreeMapDiffValue::Create => Ok(plugin_installations
                .iter()
                .cloned()
                .map(PluginInstallationAction::Install)
                .collect()),
            diff::BTreeMapDiffValue::Delete => Ok(Vec::new()),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff { .. }) => Err(anyhow!(
                "Cannot determine plugin installation actions for agent type {} from a hash-only provision config diff; component details were not loaded",
                name.0.log_color_highlight()
            )),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff }) => {
                Self::plugin_updates_for_change(&name.0, &diff.plugin_changes, plugin_installations)
            }
        }
    }
}

fn content_changed_file_paths(diff: &AgentTypeProvisionConfigDiff) -> BTreeSet<String> {
    diff.file_changes
        .iter()
        .filter_map(|(path, change)| match change {
            diff::BTreeMapDiffValue::Create => Some(path.clone()),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff })
                if diff.content_changed =>
            {
                Some(path.clone())
            }
            _ => None,
        })
        .collect()
}

fn resolve_archive_files(
    manifest_files: &[InitialComponentFile],
    archive_paths_by_source: &BTreeMap<String, ArchiveFilePath>,
    context: &str,
) -> anyhow::Result<BTreeMap<ArchiveFilePath, AgentFileOptions>> {
    let mut archive_files = BTreeMap::new();
    for resolved in manifest_files {
        let source = resolved.source.as_url().as_str();
        let Some(archive_path) = archive_paths_by_source.get(source) else {
            continue;
        };
        let options = AgentFileOptions {
            target_path: AgentFilePath(resolved.target.path.clone()),
            permissions: resolved.target.permissions,
        };
        if let Some(existing) = archive_files.insert(archive_path.clone(), options.clone())
            && existing != options
        {
            return Err(anyhow!(
                "Found conflicting archive mapping for source {} in {}",
                archive_path,
                context
            ));
        }
    }
    Ok(archive_files)
}

fn content_changed_tool_file_paths(diff: &diff::ToolDeploymentConfigDiff) -> BTreeSet<String> {
    diff.file_changes
        .iter()
        .filter_map(|(path, change)| match change {
            diff::BTreeMapDiffValue::Create => Some(path.clone()),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff })
                if diff.content_changed =>
            {
                Some(path.clone())
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::diff::Hash;
    use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantId;
    use std::path::Path;
    use test_r::test;

    #[test]
    async fn tool_update_map_preserves_unchanged_declarations_and_explicitly_clears_deleted_ones()
    -> anyhow::Result<()> {
        use crate::model::component::{ToolManifestDeploymentConfig, ToolManifestProvisionConfig};
        let retained = ToolName::try_from("retained").unwrap();
        let mut properties = ComponentDeployProperties {
            wasm_path: "unused.wasm".into(),
            package_metadata: None,
            static_config: vec![],
            oplog_processor_config: None,
            component_initial_card: None,
            component_env: BTreeMap::new(),
            component_files: vec![],
            component_plugins: vec![],
            agent_types: vec![],
            tools: vec![],
            tool_middlewares: vec![],
            agent_type_configs: BTreeMap::new(),
            tool_middleware_provision_configs: BTreeMap::new(),
            tool_deployment_configs: BTreeMap::from([(
                retained.clone(),
                ToolManifestDeploymentConfig {
                    tool: ToolName::try_from("source").unwrap(),
                    provision: ToolManifestProvisionConfig {
                        config: golem_common::model::json::NormalizedJsonValue::new(
                            serde_json::json!({}),
                        ),
                        env: BTreeMap::new(),
                        files: vec![],
                        plugins: vec![],
                    },
                    binding: Default::default(),
                    initial_permissions: Default::default(),
                    components: BTreeSet::new(),
                    agents: BTreeSet::new(),
                },
            )]),
        };
        let mut change = diff::ComponentDiff {
            wasm_changed: false,
            package_metadata_changed: false,
            component_config_changed: false,
            oplog_processor_config_changed: false,
            agent_type_changes: BTreeMap::new(),
            agent_type_provision_config_changes: BTreeMap::new(),
            tool_deployment_config_changes: BTreeMap::from([(
                "deleted".into(),
                diff::BTreeMapDiffValue::Delete,
            )]),
            tool_middleware_deployment_config_changes: BTreeMap::new(),
        };
        for clear in [false, true] {
            if clear {
                properties.tool_deployment_configs.clear();
            }
            let wrapped = diff::DiffForHashOf::ValueDiff {
                diff: change.clone(),
            };
            let stager = ComponentStager::new(
                reqwest::Client::new(),
                &properties,
                HashMap::new(),
                Some(&wrapped),
            )?;
            let files = stager.changed_files(&BTreeMap::new()).await?;
            let updates = stager
                .tool_deployment_config_updates_if_changed(&files)
                .await?
                .unwrap();
            assert_eq!(updates.is_empty(), clear);
            if !clear {
                assert_eq!(updates.keys().collect::<Vec<_>>(), vec![&retained]);
                assert!(updates[&retained].provision.is_none());
                assert!(updates[&retained].initial_permissions.is_none());
            }
        }
        change.tool_deployment_config_changes.clear();
        let wrapped = diff::DiffForHashOf::ValueDiff { diff: change };
        let stager = ComponentStager::new(
            reqwest::Client::new(),
            &properties,
            HashMap::new(),
            Some(&wrapped),
        )?;
        let files = stager.changed_files(&BTreeMap::new()).await?;
        assert!(
            stager
                .tool_deployment_config_updates_if_changed(&files)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[test]
    async fn upload_sizes_count_selected_wasm_and_deduplicate_file_contents() -> anyhow::Result<()>
    {
        use crate::model::app::ProvisionFile;
        use crate::model::component::{ToolManifestDeploymentConfig, ToolManifestProvisionConfig};
        use crate::model::deploy::UploadSizes;
        use golem_common::model::json::NormalizedJsonValue;

        let dir = tempfile::tempdir()?;
        let wasm_path = dir.path().join("component.wasm");
        std::fs::write(&wasm_path, [0; 137])?;
        let files = dir.path().join("files");
        std::fs::create_dir(&files)?;
        std::fs::write(files.join("a.txt"), [1; 19])?;
        std::fs::write(files.join("zero.txt"), [])?;
        let component_only = dir.path().join("component.txt");
        std::fs::write(&component_only, [4; 11])?;
        let tool_only = dir.path().join("tool.txt");
        std::fs::write(&tool_only, [5; 7])?;
        let middleware_only = dir.path().join("middleware.txt");
        std::fs::write(&middleware_only, [6; 13])?;
        let scope_provision = |sources: &[&Path]| ToolManifestProvisionConfig {
            config: NormalizedJsonValue::new(serde_json::json!({})),
            env: BTreeMap::new(),
            files: sources
                .iter()
                .map(|source| ProvisionFile {
                    source: dir.path().join("golem.yaml"),
                    file: app_raw::InitialComponentFile {
                        source_path: source.to_str().unwrap().into(),
                        target_path: AgentFilePath::from_abs_str(&format!(
                            "/{}",
                            source.file_name().unwrap().to_str().unwrap()
                        ))
                        .unwrap()
                        .0,
                        permissions: Some(AgentFilePermissions::ReadOnly),
                    },
                })
                .collect(),
            plugins: vec![],
        };
        let tool_name = ToolName::try_from("test-tool").unwrap();
        let middleware_name = ToolMiddlewareName::try_from("test-middleware").unwrap();
        let provision = AgentTypeManifestProvisionConfig {
            files: vec![ProvisionFile {
                source: dir.path().join("golem.yaml"),
                file: app_raw::InitialComponentFile {
                    source_path: files.to_str().unwrap().into(),
                    target_path: AgentFilePath::from_abs_str("/data").unwrap().0,
                    permissions: Some(AgentFilePermissions::ReadOnly),
                },
            }],
            ..Default::default()
        };
        let mut properties = ComponentDeployProperties {
            wasm_path,
            package_metadata: None,
            oplog_processor_config: None,
            static_config: vec![],
            component_initial_card: None,
            component_env: BTreeMap::new(),
            component_files: vec![manifest_file(
                url::Url::from_file_path(&component_only).unwrap().as_str(),
                "/component.txt",
            )],
            component_plugins: vec![],
            agent_types: vec![],
            tools: vec![],
            tool_middlewares: vec![],
            agent_type_configs: BTreeMap::from([
                (AgentTypeName("First".into()), provision.clone()),
                (AgentTypeName("Second".into()), provision),
            ]),
            tool_deployment_configs: BTreeMap::from([(
                tool_name.clone(),
                ToolManifestDeploymentConfig {
                    tool: tool_name.clone(),
                    provision: scope_provision(&[&tool_only, &component_only]),
                    binding: Default::default(),
                    initial_permissions: Default::default(),
                    components: BTreeSet::new(),
                    agents: BTreeSet::new(),
                },
            )]),
            tool_middleware_provision_configs: BTreeMap::from([(
                middleware_name.clone(),
                scope_provision(&[&middleware_only]),
            )]),
        };
        let client = reqwest::Client::new();
        let stager = ComponentStager::new(client.clone(), &properties, HashMap::new(), None)?;
        let manager = IfsFileManager::new(client.clone());
        manager
            .collect_file_hashes("component", stager.manifest_component_files().await?)
            .await?;
        for name in properties.agent_type_configs.keys() {
            manager
                .collect_file_hashes(&name.0, &stager.manifest_files_for_agent(name).await?)
                .await?;
        }
        manager
            .collect_file_hashes("tool", &stager.manifest_files_for_tool(&tool_name).await?)
            .await?;
        manager
            .collect_file_hashes(
                "middleware",
                &stager.manifest_files_by_tool_middleware().await?[&middleware_name],
            )
            .await?;
        let file_sizes = manager.into_file_sizes();
        std::fs::write(files.join("a.txt"), [2; 31])?;
        let created = ComponentStager::new(client.clone(), &properties, HashMap::new(), None)?
            .upload_size(&file_sizes)
            .await?
            .unwrap();
        assert_eq!(
            created,
            ComponentUploadSize {
                wasm_bytes: 137,
                file_bytes: 50
            }
        );

        let mut change = diff::ComponentDiff {
            wasm_changed: false,
            package_metadata_changed: true,
            oplog_processor_config_changed: false,
            agent_type_changes: BTreeMap::new(),
            component_config_changed: true,
            agent_type_provision_config_changes: BTreeMap::new(),
            tool_deployment_config_changes: BTreeMap::new(),
            tool_middleware_deployment_config_changes: BTreeMap::new(),
        };
        let mut sizes = BTreeMap::from([("new".into(), created)]);
        for wasm_changed in [false, true] {
            change.wasm_changed = wasm_changed;
            let wrapped = diff::DiffForHashOf::ValueDiff {
                diff: change.clone(),
            };
            let size =
                ComponentStager::new(client.clone(), &properties, HashMap::new(), Some(&wrapped))?
                    .upload_size(&file_sizes)
                    .await?
                    .unwrap();
            assert_eq!(size.wasm_bytes, 137);
            assert_eq!(size.file_bytes, 11);
            sizes.insert("changed".into(), size);
        }
        let sizes = UploadSizes::from(sizes);
        assert_eq!(sizes.total_bytes, 335);
        assert_eq!(sizes.components.len(), 2);

        change.wasm_changed = false;
        change.package_metadata_changed = false;
        change.component_config_changed = false;
        change.oplog_processor_config_changed = true;
        let wrapped = diff::DiffForHashOf::ValueDiff {
            diff: change.clone(),
        };
        let size =
            ComponentStager::new(client.clone(), &properties, HashMap::new(), Some(&wrapped))?
                .upload_size(&file_sizes)
                .await?
                .unwrap();
        assert_eq!(
            size,
            ComponentUploadSize {
                wasm_bytes: 137,
                file_bytes: 0
            }
        );

        change.oplog_processor_config_changed = false;
        for (file_change, expected_bytes) in [
            (diff::BTreeMapDiffValue::Create, 19),
            (
                diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                    diff: AgentFileDiff {
                        content_changed: true,
                        permissions_changed: false,
                    },
                }),
                19,
            ),
            (
                diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                    diff: AgentFileDiff {
                        content_changed: false,
                        permissions_changed: true,
                    },
                }),
                0,
            ),
            (diff::BTreeMapDiffValue::Delete, 0),
        ] {
            let mut agent_diff = empty_agent_diff();
            agent_diff
                .file_changes
                .insert("/data/a.txt".into(), file_change);
            change.agent_type_provision_config_changes = ["First", "Second"]
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                            diff: agent_diff.clone(),
                        }),
                    )
                })
                .collect();
            let wrapped = diff::DiffForHashOf::ValueDiff {
                diff: change.clone(),
            };
            let size =
                ComponentStager::new(client.clone(), &properties, HashMap::new(), Some(&wrapped))?
                    .upload_size(&file_sizes)
                    .await?;
            assert_eq!(
                size,
                (expected_bytes != 0).then_some(ComponentUploadSize {
                    wasm_bytes: 0,
                    file_bytes: expected_bytes
                })
            );
        }
        let mut agent_diff = empty_agent_diff();
        agent_diff
            .file_changes
            .insert("/data/zero.txt".into(), diff::BTreeMapDiffValue::Create);
        change.agent_type_provision_config_changes = BTreeMap::from([(
            "First".into(),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff: agent_diff }),
        )]);
        let wrapped = diff::DiffForHashOf::ValueDiff {
            diff: change.clone(),
        };
        assert_eq!(
            ComponentStager::new(client.clone(), &properties, HashMap::new(), Some(&wrapped))?
                .upload_size(&file_sizes)
                .await?,
            Some(ComponentUploadSize::default())
        );

        change.agent_type_provision_config_changes.clear();
        let wrapped = diff::DiffForHashOf::ValueDiff { diff: change };
        assert_eq!(
            ComponentStager::new(client.clone(), &properties, HashMap::new(), Some(&wrapped))?
                .upload_size(&file_sizes)
                .await?,
            None
        );
        assert_eq!(UploadSizes::default().total_bytes, 0);
        std::fs::remove_dir_all(files)?;
        assert!(
            ComponentStager::new(client.clone(), &properties, HashMap::new(), None)?
                .upload_size(&file_sizes)
                .await
                .is_err()
        );

        let local_file = dir.path().join("ü-a.txt");
        let canonical_source = url::Url::from_file_path(&local_file).unwrap().to_string();
        properties.component_files.clear();
        properties.tool_deployment_configs.clear();
        properties.tool_middleware_provision_configs.clear();
        for (source, expected_entries) in [
            (canonical_source.clone(), 1),
            (canonical_source.replace("%C3%BC", "%c3%bc"), 2),
            (canonical_source.replace("-a.txt", "%2Da.txt"), 2),
            (format!("{canonical_source}?download=1"), 2),
            (format!("{canonical_source}#fragment"), 2),
        ] {
            std::fs::write(&local_file, [3; 23])?;
            properties.agent_type_configs = BTreeMap::from([(
                AgentTypeName("First".into()),
                AgentTypeManifestProvisionConfig {
                    files: [
                        (source.as_str(), "/first"),
                        (source.as_str(), "/duplicate"),
                        (canonical_source.as_str(), "/canonical"),
                    ]
                    .into_iter()
                    .map(|(source, target)| ProvisionFile {
                        source: dir.path().join("golem.yaml"),
                        file: app_raw::InitialComponentFile {
                            source_path: source.into(),
                            target_path: AgentFilePath::from_abs_str(target).unwrap().0,
                            permissions: Some(AgentFilePermissions::ReadOnly),
                        },
                    })
                    .collect(),
                    ..Default::default()
                },
            )]);
            let stager = ComponentStager::new(client.clone(), &properties, HashMap::new(), None)?;
            let manager = IfsFileManager::new(client.clone());
            manager
                .collect_file_hashes(
                    "First",
                    &stager
                        .manifest_files_for_agent(&AgentTypeName("First".into()))
                        .await?,
                )
                .await?;
            let file_sizes = manager.into_file_sizes();
            assert_eq!(file_sizes, BTreeMap::from([(canonical_source.clone(), 23)]));
            std::fs::remove_file(&local_file)?;
            assert_eq!(
                stager
                    .upload_size(&file_sizes)
                    .await
                    .with_context(|| format!("Upload sizes for {source}"))?,
                Some(ComponentUploadSize {
                    wasm_bytes: 137,
                    file_bytes: 23 * expected_entries,
                })
            );
            std::fs::write(&local_file, [3; 23])?;
            let archive = stager.all_files().await?.unwrap();
            let reader = async_zip::tokio::read::seek::ZipFileReader::with_tokio(
                tokio::io::BufReader::new(archive.open_archive().await?),
            )
            .await?;
            assert_eq!(reader.file().entries().len() as u64, expected_entries);
        }
        Ok(())
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn upload_sizes_reuse_remote_hash_pass_without_loading_contents() -> anyhow::Result<()> {
        use crate::model::app::ProvisionFile;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    let chunks = if uri.path() == "/empty" {
                        vec![]
                    } else {
                        vec![Ok::<_, std::io::Error>("hello"), Ok(" world!")]
                    };
                    axum::body::Body::from_stream(futures_util::stream::iter(chunks))
                }
            });
            axum::serve(listener, app).await.unwrap();
        }));
        let dir = tempfile::tempdir()?;
        let wasm_path = dir.path().join("component.wasm");
        std::fs::write(&wasm_path, [0; 137])?;
        let provision = AgentTypeManifestProvisionConfig {
            files: ["/first", "/second", "/empty"]
                .into_iter()
                .map(|target| ProvisionFile {
                    source: dir.path().join("golem.yaml"),
                    file: app_raw::InitialComponentFile {
                        source_path: format!(
                            "{base}/{}",
                            if target == "/empty" {
                                "empty"
                            } else {
                                "shared"
                            }
                        )
                        .as_str()
                        .into(),
                        target_path: AgentFilePath::from_abs_str(target).unwrap().0,
                        permissions: Some(AgentFilePermissions::ReadOnly),
                    },
                })
                .collect(),
            ..Default::default()
        };
        let properties = ComponentDeployProperties {
            wasm_path,
            package_metadata: None,
            oplog_processor_config: None,
            static_config: vec![],
            component_initial_card: None,
            component_env: BTreeMap::new(),
            component_files: vec![],
            component_plugins: vec![],
            agent_types: vec![],
            tools: vec![],
            tool_middlewares: vec![],
            agent_type_configs: BTreeMap::from([
                (AgentTypeName("First".into()), provision.clone()),
                (AgentTypeName("Second".into()), provision),
            ]),
            tool_deployment_configs: BTreeMap::new(),
            tool_middleware_provision_configs: BTreeMap::new(),
        };
        let client = reqwest::Client::new();
        let stager = ComponentStager::new(client.clone(), &properties, HashMap::new(), None)?;
        let manager = IfsFileManager::new(client.clone());
        for name in properties.agent_type_configs.keys() {
            let hashes = manager
                .collect_file_hashes(&name.0, &stager.manifest_files_for_agent(name).await?)
                .await?;
            assert_eq!(hashes[0].hash, blake3::hash(b"hello world!"));
            assert_eq!(hashes[1].hash, blake3::hash(b"hello world!"));
            assert_eq!(hashes[2].hash, blake3::hash(b""));
        }
        let file_sizes = manager.into_file_sizes();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            file_sizes,
            BTreeMap::from([(format!("{base}/shared"), 12), (format!("{base}/empty"), 0)])
        );
        for _ in 0..2 {
            assert_eq!(
                stager.upload_size(&file_sizes).await?,
                Some(ComponentUploadSize {
                    wasm_bytes: 137,
                    file_bytes: 12,
                })
            );
            assert_eq!(requests.load(Ordering::SeqCst), 2);
        }
        let _archive = stager.all_files().await?.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 4);
        Ok(())
    }

    fn manifest_file(source: &str, target: &str) -> InitialComponentFile {
        InitialComponentFile {
            source: InitialComponentFileSource::new(source, Path::new("manifest.yaml")).unwrap(),
            target: CanonicalFilePathWithPermissions {
                path: AgentFilePath::from_abs_str(target).unwrap().0,
                permissions: AgentFilePermissions::ReadOnly,
            },
        }
    }

    #[test]
    fn component_archive_mapping_uses_partial_archive_names() {
        let changed_source = "https://example.com/z/config.json";
        let files = vec![manifest_file(changed_source, "/config.json")];
        let partial_paths =
            resolve_archive_paths_for_sources([url::Url::parse(changed_source).unwrap()]).unwrap();
        let complete_paths = resolve_archive_paths_for_sources([
            url::Url::parse("https://example.com/a/config.json").unwrap(),
            url::Url::parse(changed_source).unwrap(),
        ])
        .unwrap();

        let resolved = resolve_archive_files(&files, &partial_paths, "component manifest").unwrap();

        assert_eq!(
            complete_paths.get(changed_source).unwrap(),
            &ArchiveFilePath::from_abs_str("/.golem-ifs/config-2.json").unwrap()
        );
        assert!(
            resolved
                .contains_key(&ArchiveFilePath::from_abs_str("/.golem-ifs/config.json").unwrap())
        );
        assert!(
            !resolved
                .contains_key(&ArchiveFilePath::from_abs_str("/.golem-ifs/config-2.json").unwrap())
        );
    }

    #[test]
    fn component_archive_mapping_rejects_one_source_with_different_targets() {
        let source = "https://example.com/config.json";
        let files = vec![
            manifest_file(source, "/first.json"),
            manifest_file(source, "/second.json"),
        ];
        let paths = resolve_archive_paths_for_sources([url::Url::parse(source).unwrap()]).unwrap();

        let error = resolve_archive_files(&files, &paths, "component manifest").unwrap_err();

        assert!(error.to_string().contains("conflicting archive mapping"));
    }

    fn agent_id() -> AgentTypeName {
        AgentTypeName("Cart".to_string())
    }

    fn empty_agent_diff() -> AgentTypeProvisionConfigDiff {
        AgentTypeProvisionConfigDiff {
            env_changes: BTreeMap::new(),
            file_changes: BTreeMap::new(),
            plugin_changes: BTreeMap::new(),
            config_changes: BTreeMap::new(),
            initial_permission_changed: false,
        }
    }

    fn plugin_installation(grant_id: uuid::Uuid) -> PluginInstallation {
        PluginInstallation {
            installation_name: grant_id.to_string(),
            source: PluginInstallationSource::Grant(PluginGrantSource {
                environment_plugin_grant_id: EnvironmentPluginGrantId(grant_id),
            }),
            priority: PluginPriority(10),
            parameters: BTreeMap::from([("key".to_string(), "value".to_string())]),
        }
    }

    #[test]
    fn processor_components_install_in_list_order_under_distinct_names() {
        let installation = |name: &str, component: &str| app_raw::PluginInstallation {
            installation_name: name.to_string(),
            account: None,
            name: None,
            version: None,
            component: Some(ComponentName(component.to_string())),
            parameters: Default::default(),
        };
        let manifest = [
            installation("metrics", "pkg:exporter"),
            installation("audit", "pkg:exporter"),
            installation("trace", "pkg:tracer"),
        ];

        let resolved = manifest
            .iter()
            .enumerate()
            .map(|(index, plugin)| resolve_plugin_installation(&HashMap::new(), index, plugin))
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();

        assert_eq!(
            resolved
                .iter()
                .map(|plugin| (plugin.installation_name.as_str(), plugin.priority))
                .collect::<Vec<_>>(),
            [
                ("metrics", PluginPriority(0)),
                ("audit", PluginPriority(1)),
                ("trace", PluginPriority(2))
            ]
        );
        assert!(matches!(
            &resolved[1].source,
            PluginInstallationSource::Component(source) if source.component_name.0 == "pkg:exporter"
        ));
    }

    #[test]
    fn middleware_refreshes_a_processor_component_only_when_its_version_changed() {
        let middleware = |name: &str, version: &str| {
            let plugin = diff::PluginInstallation {
                installation_name: "audit".to_string(),
                priority: 0,
                name: "pkg:processor".to_string(),
                version: version.to_string(),
                grant_id: None,
                parameters: BTreeMap::new(),
            };
            (
                name.to_string(),
                diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                    diff: diff::ToolMiddlewareDeploymentConfig {
                        definition: golem_common::schema::tool::ToolMiddleware {
                            name: name.to_string(),
                            version: "1.0.0".to_string(),
                            aliases: vec![],
                            doc: Default::default(),
                            scope: golem_common::schema::tool::ToolMiddlewareScope::Universal,
                            skip_on_cache_hit: false,
                            parameter_schema: golem_common::schema::SchemaGraph::empty(),
                        },
                        config: golem_common::model::json::NormalizedJsonValue::new(
                            serde_json::json!({}),
                        ),
                        env: BTreeMap::new(),
                        files_by_path: BTreeMap::new(),
                        plugins_by_installation_name: BTreeMap::from([(
                            "audit".to_string(),
                            plugin,
                        )]),
                    },
                }),
            )
        };
        // `env-only` keeps the installed processor version, `repinned` has a newer one, and
        // `untouched` is not in the diff at all.
        let diff = ComponentDiff::Diff {
            diff: diff::ComponentDiff {
                wasm_changed: false,
                package_metadata_changed: false,
                oplog_processor_config_changed: false,
                agent_type_changes: BTreeMap::new(),
                component_config_changed: false,
                agent_type_provision_config_changes: BTreeMap::new(),
                tool_deployment_config_changes: BTreeMap::new(),
                tool_middleware_deployment_config_changes: BTreeMap::from([
                    middleware("env-only", "v1"),
                    middleware("repinned", "v2"),
                ]),
            },
        };

        assert!(!diff.middleware_plugin_changed("env-only", "audit", "v1"));
        assert!(diff.middleware_plugin_changed("repinned", "audit", "v1"));
        assert!(!diff.middleware_plugin_changed("untouched", "audit", "v1"));
        assert!(ComponentDiff::All.middleware_plugin_changed("untouched", "audit", "v1"));
    }

    #[test]
    fn middleware_plugin_updates_refresh_a_processor_component_only_when_told() {
        let installed = InstalledPlugin {
            installation_id: Default::default(),
            installation_name: "audit".to_string(),
            environment_plugin_grant_id: None,
            priority: PluginPriority(0),
            parameters: BTreeMap::new(),
            plugin_registration_id: None,
            plugin_name: "pkg:processor".to_string(),
            plugin_version: "v1".to_string(),
            oplog_processor_component_id: None,
            oplog_processor_component_revision: None,
            installed_by: golem_common::model::account::AccountId(uuid::Uuid::nil()),
        };
        let current = BTreeMap::from([("audit", &installed)]);
        let requested = || {
            vec![PluginInstallation {
                installation_name: "audit".to_string(),
                source: PluginInstallationSource::Component(PluginComponentSource {
                    component_name: ComponentName("pkg:processor".to_string()),
                }),
                priority: PluginPriority(0),
                parameters: BTreeMap::new(),
            }]
        };

        let kept = middleware_plugin_updates(&current, requested(), |_, version| {
            assert_eq!(version, "v1");
            false
        });
        let refreshed = middleware_plugin_updates(&current, requested(), |_, _| true);

        assert!(kept.is_empty());
        assert!(matches!(
            refreshed.as_slice(),
            [PluginInstallationAction::Update(update)] if update.refresh_component
        ));
    }

    #[test]
    fn unchanged_wasm_omits_tool_replacement_and_config_updates() {
        let diff = ComponentDiff::new(Some(&diff::DiffForHashOf::ValueDiff {
            diff: diff::ComponentDiff {
                component_config_changed: false,
                wasm_changed: false,
                package_metadata_changed: false,
                oplog_processor_config_changed: false,
                agent_type_changes: BTreeMap::new(),
                agent_type_provision_config_changes: BTreeMap::new(),
                tool_deployment_config_changes: BTreeMap::new(),
                tool_middleware_deployment_config_changes: BTreeMap::new(),
            },
        }))
        .unwrap();

        assert!(!diff.wasm_changed());
        assert!(!diff.agent_types_changed());
        assert!(!diff.tools_changed());
    }

    #[test]
    fn declaration_only_change_stages_agent_types_without_wasm() {
        let diff = ComponentDiff::new(Some(&diff::DiffForHashOf::ValueDiff {
            diff: diff::ComponentDiff {
                component_config_changed: false,
                wasm_changed: false,
                package_metadata_changed: false,
                oplog_processor_config_changed: false,
                agent_type_changes: BTreeMap::from([(
                    "Counter".to_string(),
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff {
                        new_hash: Hash::empty(),
                        current_hash: Hash::empty(),
                    }),
                )]),
                agent_type_provision_config_changes: BTreeMap::new(),
                tool_deployment_config_changes: BTreeMap::new(),
                tool_middleware_deployment_config_changes: BTreeMap::new(),
            },
        }))
        .unwrap();

        assert!(!diff.wasm_changed());
        assert!(diff.agent_types_changed());
        assert!(!diff.provision_config_changed());
    }

    #[test]
    fn component_config_change_requires_provision_update_and_baseline_files() {
        let diff = ComponentDiff::new(Some(&diff::DiffForHashOf::ValueDiff {
            diff: diff::ComponentDiff {
                component_config_changed: true,
                wasm_changed: false,
                package_metadata_changed: false,
                oplog_processor_config_changed: false,
                agent_type_changes: BTreeMap::new(),
                agent_type_provision_config_changes: BTreeMap::new(),
                tool_deployment_config_changes: BTreeMap::new(),
                tool_middleware_deployment_config_changes: BTreeMap::new(),
            },
        }))
        .unwrap();

        assert!(diff.component_config_changed());
        assert!(diff.provision_config_changed());
        assert!(!diff.wasm_changed());
    }

    #[test]
    fn wasm_only_change_does_not_stage_provision_config() {
        let diff = ComponentDiff::new(Some(&diff::DiffForHashOf::ValueDiff {
            diff: diff::ComponentDiff {
                component_config_changed: false,
                wasm_changed: true,
                package_metadata_changed: false,
                oplog_processor_config_changed: false,
                agent_type_changes: BTreeMap::new(),
                agent_type_provision_config_changes: BTreeMap::new(),
                tool_deployment_config_changes: BTreeMap::new(),
                tool_middleware_deployment_config_changes: BTreeMap::new(),
            },
        }))
        .unwrap();

        assert!(diff.wasm_changed());
        assert!(!diff.provision_config_changed());
    }

    #[test]
    fn provision_only_change_stages_provision_config_without_wasm() {
        let diff = ComponentDiff::new(Some(&diff::DiffForHashOf::ValueDiff {
            diff: diff::ComponentDiff {
                component_config_changed: false,
                wasm_changed: false,
                package_metadata_changed: false,
                oplog_processor_config_changed: false,
                agent_type_changes: BTreeMap::new(),
                agent_type_provision_config_changes: BTreeMap::new(),
                tool_deployment_config_changes: BTreeMap::from([(
                    "grep".to_string(),
                    diff::BTreeMapDiffValue::Create,
                )]),
                tool_middleware_deployment_config_changes: BTreeMap::new(),
            },
        }))
        .unwrap();

        assert!(!diff.wasm_changed());
        assert!(diff.provision_config_changed());
    }

    #[test]
    fn binding_only_tool_change_does_not_replace_definitions() {
        let diff = ComponentDiff::new(Some(&diff::DiffForHashOf::ValueDiff {
            diff: diff::ComponentDiff {
                component_config_changed: false,
                wasm_changed: false,
                package_metadata_changed: false,
                oplog_processor_config_changed: false,
                agent_type_changes: BTreeMap::new(),
                agent_type_provision_config_changes: BTreeMap::new(),
                tool_deployment_config_changes: BTreeMap::from([(
                    "grep".to_string(),
                    diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                        diff: diff::ToolDeploymentConfigDiff {
                            definition_changed: false,
                            tool_changed: false,
                            initial_permissions_changed: false,
                            config_changed: false,
                            env_changes: BTreeMap::new(),
                            file_changes: BTreeMap::new(),
                            plugin_changes: BTreeMap::new(),
                            binding_changed: true,
                            components_changed: false,
                            agents_changed: false,
                        },
                    }),
                )]),
                tool_middleware_deployment_config_changes: BTreeMap::new(),
            },
        }))
        .unwrap();

        assert!(diff.provision_config_changed());
        assert!(!diff.tools_changed());
        assert_eq!(
            diff.changed_tool_names().unwrap(),
            BTreeSet::from(["grep".to_string()])
        );
    }

    #[test]
    fn component_hash_diff_is_not_treated_as_all_changed() {
        let diff = diff::DiffForHashOf::<diff::Component>::HashDiff {
            new_hash: Hash::empty(),
            current_hash: Hash::new(blake3::hash(b"current")),
        };

        let result = ComponentDiff::new(Some(&diff));

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("hash-only diff"));
    }

    #[test]
    fn value_diff_without_plugin_changes_emits_no_plugin_actions() {
        let agent_id = agent_id();
        let agent_diff = empty_agent_diff();
        let agent_change =
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff: agent_diff });
        let grant_id = uuid::Uuid::from_u128(1);
        let plugins = vec![plugin_installation(grant_id)];

        let updates = ComponentStager::plugin_updates_for_agent_change(
            &agent_id,
            Some(&agent_change),
            &plugins,
        )
        .unwrap();

        assert!(updates.is_empty());
    }

    #[test]
    fn create_provision_config_installs_manifest_plugins() {
        let agent_id = agent_id();
        let grant_id = uuid::Uuid::from_u128(1);
        let plugins = vec![plugin_installation(grant_id)];

        let updates = ComponentStager::plugin_updates_for_agent_change(
            &agent_id,
            Some(&diff::BTreeMapDiffValue::Create),
            &plugins,
        )
        .unwrap();

        assert_eq!(updates.len(), 1);
        assert!(matches!(
            &updates[0],
            PluginInstallationAction::Install(plugin)
                if plugin.source
                    == PluginInstallationSource::Grant(PluginGrantSource {
                        environment_plugin_grant_id: EnvironmentPluginGrantId(grant_id)
                    })
        ));
    }

    #[test]
    fn plugin_hash_diff_error_names_plugin_action_context() {
        let agent_id = agent_id();
        let agent_change = diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::HashDiff {
            new_hash: Hash::empty(),
            current_hash: Hash::new(blake3::hash(b"current")),
        });

        let err =
            ComponentStager::plugin_updates_for_agent_change(&agent_id, Some(&agent_change), &[])
                .unwrap_err();

        assert!(
            err.to_string()
                .contains("Cannot determine plugin installation actions")
        );
        assert!(err.to_string().contains("Cart"));
    }

    #[test]
    fn plugin_diff_emits_targeted_actions() {
        let agent_id = agent_id();
        let install_grant_id = uuid::Uuid::from_u128(1);
        let uninstall_grant_id = uuid::Uuid::from_u128(2);
        let update_grant_id = uuid::Uuid::from_u128(3);

        let mut agent_diff = empty_agent_diff();
        agent_diff.plugin_changes.insert(
            install_grant_id.to_string(),
            diff::BTreeMapDiffValue::Create,
        );
        agent_diff.plugin_changes.insert(
            uninstall_grant_id.to_string(),
            diff::BTreeMapDiffValue::Delete,
        );
        agent_diff.plugin_changes.insert(
            update_grant_id.to_string(),
            diff::BTreeMapDiffValue::Update(diff::PluginInstallationDiff {
                source_changed: false,
                version_changed: false,
                priority_changed: true,
                parameters_changed: true,
            }),
        );
        let agent_change =
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff: agent_diff });
        let plugins = vec![
            plugin_installation(install_grant_id),
            plugin_installation(update_grant_id),
        ];

        let updates = ComponentStager::plugin_updates_for_agent_change(
            &agent_id,
            Some(&agent_change),
            &plugins,
        )
        .unwrap();

        assert_eq!(updates.len(), 3);
        assert!(matches!(
            &updates[0],
            PluginInstallationAction::Install(plugin)
                if plugin.source
                    == PluginInstallationSource::Grant(PluginGrantSource {
                        environment_plugin_grant_id: EnvironmentPluginGrantId(install_grant_id)
                    })
        ));
        assert!(matches!(
            &updates[1],
            PluginInstallationAction::Uninstall(plugin)
                if plugin.installation_name == uninstall_grant_id.to_string()
        ));
        assert!(matches!(
            &updates[2],
            PluginInstallationAction::Update(plugin)
                if plugin.installation_name == update_grant_id.to_string()
                    && plugin.new_priority == Some(PluginPriority(10))
                    && plugin.new_parameters == Some(BTreeMap::from([("key".to_string(), "value".to_string())]))
        ));
    }

    #[test]
    fn rebuilt_processor_component_refreshes_the_installation_in_place() {
        let agent_id = agent_id();
        let mut agent_diff = empty_agent_diff();
        agent_diff.plugin_changes.insert(
            "audit".to_string(),
            diff::BTreeMapDiffValue::Update(diff::PluginInstallationDiff {
                source_changed: false,
                version_changed: true,
                priority_changed: false,
                parameters_changed: false,
            }),
        );
        agent_diff.plugin_changes.insert(
            "metrics".to_string(),
            diff::BTreeMapDiffValue::Update(diff::PluginInstallationDiff {
                source_changed: true,
                version_changed: true,
                priority_changed: false,
                parameters_changed: false,
            }),
        );
        let agent_change =
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff { diff: agent_diff });
        let processor = |name: &str| PluginInstallation {
            installation_name: name.to_string(),
            source: PluginInstallationSource::Component(PluginComponentSource {
                component_name: ComponentName(format!("{name}-processor")),
            }),
            priority: PluginPriority(0),
            parameters: BTreeMap::new(),
        };

        let updates = ComponentStager::plugin_updates_for_agent_change(
            &agent_id,
            Some(&agent_change),
            &[processor("audit"), processor("metrics")],
        )
        .unwrap();

        assert!(matches!(
            updates.as_slice(),
            [
                PluginInstallationAction::Update(refresh),
                PluginInstallationAction::Uninstall(_),
                PluginInstallationAction::Install(_),
            ] if refresh.installation_name == "audit"
                && refresh.refresh_component
                && refresh.new_priority.is_none()
                && refresh.new_parameters.is_none()
        ));
    }

    #[test]
    fn content_changed_file_paths_ignores_permission_only_updates_and_deletes() {
        let mut agent_diff = empty_agent_diff();
        agent_diff
            .file_changes
            .insert("/created.txt".to_string(), diff::BTreeMapDiffValue::Create);
        agent_diff.file_changes.insert(
            "/content.txt".to_string(),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                diff: AgentFileDiff {
                    content_changed: true,
                    permissions_changed: false,
                },
            }),
        );
        agent_diff.file_changes.insert(
            "/permissions.txt".to_string(),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                diff: AgentFileDiff {
                    content_changed: false,
                    permissions_changed: true,
                },
            }),
        );
        agent_diff
            .file_changes
            .insert("/deleted.txt".to_string(), diff::BTreeMapDiffValue::Delete);

        let paths = content_changed_file_paths(&agent_diff);

        assert_eq!(
            paths,
            BTreeSet::from(["/content.txt".to_string(), "/created.txt".to_string()])
        );
    }

    #[test]
    fn content_changed_tool_file_paths_ignores_permission_only_updates_and_deletes() {
        let mut tool_diff = diff::ToolDeploymentConfigDiff {
            definition_changed: false,
            tool_changed: false,
            initial_permissions_changed: false,
            config_changed: false,
            env_changes: BTreeMap::new(),
            file_changes: BTreeMap::new(),
            plugin_changes: BTreeMap::new(),
            binding_changed: false,
            components_changed: false,
            agents_changed: false,
        };
        tool_diff
            .file_changes
            .insert("/created.txt".to_string(), diff::BTreeMapDiffValue::Create);
        tool_diff.file_changes.insert(
            "/content.txt".to_string(),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                diff: AgentFileDiff {
                    content_changed: true,
                    permissions_changed: false,
                },
            }),
        );
        tool_diff.file_changes.insert(
            "/permissions.txt".to_string(),
            diff::BTreeMapDiffValue::Update(diff::DiffForHashOf::ValueDiff {
                diff: AgentFileDiff {
                    content_changed: false,
                    permissions_changed: true,
                },
            }),
        );
        tool_diff
            .file_changes
            .insert("/deleted.txt".to_string(), diff::BTreeMapDiffValue::Delete);

        assert_eq!(
            content_changed_tool_file_paths(&tool_diff),
            BTreeSet::from(["/content.txt".to_string(), "/created.txt".to_string()])
        );
    }
}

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

use super::http_api::HttpApiDeploymentDeployProperties;
use super::mcp::McpDeploymentDeployProperties;
use crate::bridge_gen::{
    BridgeMode, bridge_client_directory_name, tool_bridge_client_directory_name,
};
use crate::fs;
use crate::log::LogColorize;
use crate::model::app::app_builder::{build_application, build_application_preload};
use crate::model::app_raw;
use crate::model::cascade::error::StoreGetValueError;
use crate::model::cascade::layer::Layer;
use crate::model::cascade::property::Property;
use crate::model::cascade::property::json::JsonProperty;
use crate::model::cascade::property::map::{MapMergeMode, MapProperty};
use crate::model::cascade::property::optional::{OptionalProperty, OptionalPropertyTraceElem};
use crate::model::cascade::property::tool_bindings::{ToolBindingState, ToolBindingsProperty};
use crate::model::cascade::property::vec::{VecMergeMode, VecProperty};
use crate::model::cascade::store::Store;
use crate::model::cli_output::StructuredOutput;
use crate::model::config::resolver::{ConfigFieldPlan, ConfigLayer, ConfigSchemaResolution};
use crate::model::config::{CONFIG_FIELD, PRESETS_FIELD, manifest_property_origin};
use crate::model::language::GuestLanguage;
use crate::model::repl::ReplLanguage;
use crate::model::template_render::TemplateRender;
use crate::model::text_format::{NoTextOutput, TextOutput};
use crate::model::tool_deployment::{
    ToolEntityPath, ToolValidationCode, ToolValidationIssue, ToolValidationPhase, add_tool_issues,
};
use crate::validation::{ValidatedResult, ValidationBuilder};
use anyhow::{Context, anyhow};
use golem_common::model::agent::AgentTypeName;
use golem_common::model::application::ApplicationName;
use golem_common::model::component::{AgentFilePermissions, CanonicalFilePath, ComponentName};
use golem_common::model::deployment::DeploymentRetryPolicyDefault;
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentName;
use golem_common::model::quota::{ResourceDefinitionCreation, ResourceName};
use golem_common::model::tool::ToolName;
use golem_common::model::tool_middleware::{ToolMiddlewareInstallation, ToolMiddlewareName};
use golem_common::model::validate_lower_kebab_case_identifier;
use golem_common::schema::AgentTypeSchema;
use golem_common::schema::config::{ConfigCatalogSources, ConfigError, ConfigOrigin, ConfigSchema};
use golem_common::schema::tool::Tool;
use heck::{
    ToKebabCase, ToLowerCamelCase, ToPascalCase, ToShoutyKebabCase, ToShoutySnakeCase, ToSnakeCase,
    ToTitleCase, ToTrainCase, ToUpperCamelCase,
};
use indexmap::IndexMap;
use itertools::Itertools;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Formatter;
use std::fmt::{Debug, Display};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use strum::IntoEnumIterator;
use url::Url;

pub(crate) const TEMP_DIR: &str = "golem-temp";
const APP_ENV_PRESET_PREFIX: &str = "app-env:";

#[derive(Clone, Debug, Default)]
pub struct BuildConfig {
    pub skip_up_to_date_checks: bool,
    pub skip_check: bool,
    pub steps_filter: HashSet<AppBuildStep>,
    pub size_report: Option<BuildSizeReport>,
    pub custom_bridge_sdk_target: Option<CustomBridgeSdkTarget>,
    pub repl_bridge_sdk_target: Option<CustomBridgeSdkTarget>,
}

#[derive(Clone, Debug)]
pub enum BuildSizeReport {
    Raw,
    RawAndGzip,
}

impl BuildConfig {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn with_skip_up_to_date_checks(mut self, skip_up_to_date_checks: bool) -> Self {
        self.skip_up_to_date_checks = skip_up_to_date_checks;
        self
    }

    pub fn with_skip_check(mut self, skip_check: bool) -> Self {
        self.skip_check = skip_check;
        self
    }

    pub fn with_size_report(mut self, include_gzip: bool) -> Self {
        self.size_report = Some(if include_gzip {
            BuildSizeReport::RawAndGzip
        } else {
            BuildSizeReport::Raw
        });
        self
    }

    pub fn with_steps_filter(mut self, steps_filter: HashSet<AppBuildStep>) -> Self {
        self.steps_filter = steps_filter;
        self
    }

    pub fn with_custom_bridge_sdk_target(
        mut self,
        custom_bridge_sdk_target: CustomBridgeSdkTarget,
    ) -> Self {
        self.custom_bridge_sdk_target = Some(custom_bridge_sdk_target);
        self
    }

    pub fn with_repl_bridge_sdk_target(
        mut self,
        repl_bridge_sdk_target: CustomBridgeSdkTarget,
    ) -> Self {
        self.repl_bridge_sdk_target = Some(repl_bridge_sdk_target);
        self
    }

    pub fn should_run_step(&self, step: AppBuildStep) -> bool {
        if self.steps_filter.is_empty() {
            !(matches!(step, AppBuildStep::Check) && self.skip_check)
        } else {
            self.steps_filter.contains(&step)
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApplicationConfig {
    pub offline: bool,
    pub dev_mode: bool,
    pub should_colorize: bool,
    pub enable_wasmtime_fs_cache: bool,
}

#[derive(Debug, Clone)]
pub struct LoadedRawApps {
    pub app_root_dir: PathBuf,
    pub root_manifest: PathBuf,
    pub calling_working_dir: PathBuf,
    pub raw_apps: Vec<app_raw::ApplicationWithSource>,
}

#[derive(Debug, Clone)]
pub enum ApplicationSourceMode {
    Automatic,
    ByRootManifest(PathBuf),
    Preloaded(LoadedRawApps),
    None,
}

#[derive(Debug, Clone)]
pub enum ApplicationComponentSelectMode {
    CurrentDir,
    All,
    Explicit(Vec<ComponentName>),
}

impl ApplicationComponentSelectMode {
    pub fn all_or_explicit(component_names: Vec<ComponentName>) -> Self {
        if component_names.is_empty() {
            ApplicationComponentSelectMode::All
        } else {
            ApplicationComponentSelectMode::Explicit(component_names)
        }
    }

    pub fn current_dir_or_explicit(component_names: Vec<ComponentName>) -> Self {
        if component_names.is_empty() {
            ApplicationComponentSelectMode::CurrentDir
        } else {
            ApplicationComponentSelectMode::Explicit(component_names)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum CleanMode {
    All,
    SelectedComponentsOnly,
}

#[derive(Debug, Clone)]
pub struct DynamicHelpSections {
    environments: bool,
    components: bool,
    custom_commands: bool,
    builtin_commands: BTreeSet<String>,
    api_definitions: bool,
    api_deployments: bool,
}

impl DynamicHelpSections {
    pub fn show_all(builtin_commands: BTreeSet<String>) -> Self {
        Self {
            environments: true,
            components: true,
            custom_commands: true,
            builtin_commands,
            api_definitions: true,
            api_deployments: true,
        }
    }

    pub fn show_components() -> Self {
        Self {
            environments: true,
            components: true,
            custom_commands: false,
            builtin_commands: Default::default(),
            api_definitions: false,
            api_deployments: false,
        }
    }

    pub fn show_custom_commands(builtin_commands: BTreeSet<String>) -> Self {
        Self {
            environments: false,
            components: false,
            custom_commands: true,
            builtin_commands,
            api_definitions: false,
            api_deployments: false,
        }
    }

    pub fn show_api_definitions() -> Self {
        Self {
            environments: false,
            components: false,
            custom_commands: false,
            builtin_commands: Default::default(),
            api_definitions: true,
            api_deployments: false,
        }
    }

    pub fn show_api_deployments() -> Self {
        Self {
            environments: false,
            components: true,
            custom_commands: false,
            builtin_commands: Default::default(),
            api_definitions: true,
            api_deployments: false,
        }
    }

    pub fn environments(&self) -> bool {
        self.environments
    }

    pub fn components(&self) -> bool {
        self.components
    }

    pub fn custom_commands(&self) -> bool {
        self.custom_commands
    }

    pub fn builtin_commands(&self) -> &BTreeSet<String> {
        &self.builtin_commands
    }

    pub fn api_definitions(&self) -> bool {
        self.api_definitions
    }

    pub fn api_deployments(&self) -> bool {
        self.api_deployments
    }
}

#[derive(Debug)]
pub struct ComponentStubInterfaces {
    pub stub_interface_name: String,
    pub component_name: ComponentName,
    pub exported_interfaces_per_stub_resource: BTreeMap<String, String>,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[clap(rename_all = "kebab_case")]
pub enum AppBuildStep {
    Check,
    Build,
    GenBridge,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum SubjectSource {
    Local { component_name: ComponentName },
    RemoteRelease,
    EnvironmentTool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct EnvironmentToolBridgeRequests {
    pub wildcard: bool,
    pub names: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum ComponentDependency {
    Agent {
        component_name: ComponentName,
        agent_type_name: AgentTypeName,
    },
    Tool {
        source: SubjectSource,
        tool_name: ToolName,
    },
}

impl ComponentDependency {
    pub fn component_name(&self) -> Option<&ComponentName> {
        match self {
            ComponentDependency::Agent { component_name, .. } => Some(component_name),
            ComponentDependency::Tool { source, .. } => match source {
                SubjectSource::Local { component_name } => Some(component_name),
                SubjectSource::RemoteRelease | SubjectSource::EnvironmentTool => None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BridgeSdkTargetSource {
    Local {
        component_name: ComponentName,
    },
    McpImport {
        import_index: u32,
        projection_digest: String,
        #[serde(skip)]
        manifest_source: PathBuf,
    },
    AmbientNative {
        environment_id: golem_common::model::environment::EnvironmentId,
        release_id: golem_common::model::tool_release::ToolReleaseId,
        version: String,
        metadata_version: String,
        metadata_digest: golem_common::model::diff::Hash,
        source_digest: golem_common::model::diff::Hash,
        #[serde(skip)]
        manifest_source: PathBuf,
    },
    RemoteRelease {
        release_id: golem_common::model::tool_release::ToolReleaseId,
        version: String,
        metadata_version: String,
        metadata_digest: golem_common::model::diff::Hash,
        source_digest: golem_common::model::diff::Hash,
        #[serde(skip)]
        manifest_source: PathBuf,
    },
}

impl BridgeSdkTargetSource {
    pub fn local(component_name: ComponentName) -> Self {
        Self::Local { component_name }
    }

    pub fn component_name(&self) -> Option<&ComponentName> {
        match self {
            Self::Local { component_name } => Some(component_name),
            Self::RemoteRelease { .. } | Self::McpImport { .. } | Self::AmbientNative { .. } => {
                None
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeSdkTarget {
    pub source: BridgeSdkTargetSource,
    pub subject: BridgeSdkTargetSubject,
    pub target_language: GuestLanguage,
    pub bridge_mode: BridgeMode,
    pub output_dir: PathBuf,
    pub rust_config: crate::bridge_gen::rust::RustBridgeGeneratorConfig,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BridgeSdkTargetSubject {
    Agent(AgentTypeSchema),
    Tool { definition: Tool, rpc_name: String },
}

impl BridgeSdkTargetSubject {
    pub fn kind(&self) -> BridgeSdkTargetKind {
        match self {
            BridgeSdkTargetSubject::Agent(_) => BridgeSdkTargetKind::Agent,
            BridgeSdkTargetSubject::Tool { .. } => BridgeSdkTargetKind::Tool,
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            BridgeSdkTargetSubject::Agent(agent_type) => agent_type.type_name.as_str(),
            BridgeSdkTargetSubject::Tool { rpc_name, .. } => rpc_name,
        }
    }

    pub fn as_agent(&self) -> Option<&AgentTypeSchema> {
        match self {
            BridgeSdkTargetSubject::Agent(agent_type) => Some(agent_type),
            BridgeSdkTargetSubject::Tool { .. } => None,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum BridgeSdkTargetKind {
    Agent,
    Tool,
}

impl BridgeSdkTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Tool => "tool",
        }
    }

    /// Every guest language generates agent clients in both modes and guest tool
    /// clients; no language generates external tool clients.
    pub fn supports(self, bridge_mode: BridgeMode, _language: GuestLanguage) -> bool {
        match (self, bridge_mode) {
            (Self::Agent, _) | (Self::Tool, BridgeMode::Guest) => true,
            (Self::Tool, BridgeMode::External) => false,
        }
    }

    pub fn supported_languages(
        self,
        bridge_mode: BridgeMode,
    ) -> impl Iterator<Item = GuestLanguage> {
        GuestLanguage::iter().filter(move |language| self.supports(bridge_mode, *language))
    }

    pub fn supported_language_names(self, bridge_mode: BridgeMode) -> String {
        self.supported_languages(bridge_mode)
            .map(|language| language.to_string())
            .join(", ")
    }

    pub fn support_error(self, bridge_mode: BridgeMode, language: GuestLanguage) -> Option<String> {
        if self.supports(bridge_mode, language) {
            return None;
        }

        let supported_language_names = self.supported_language_names(bridge_mode);
        if supported_language_names.is_empty() {
            Some(format!(
                "{bridge_mode} {self} bridge SDKs are not supported yet"
            ))
        } else {
            Some(format!(
                "{bridge_mode} {self} bridge SDKs are only supported for {supported_language_names} yet; {language} is not supported"
            ))
        }
    }
}

impl Display for BridgeSdkTargetKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct CustomBridgeSdkTarget {
    pub agent_type_names: HashSet<AgentTypeName>,
    pub target_language: Option<GuestLanguage>,
    pub output_dir: Option<PathBuf>,
    pub rust_config: crate::bridge_gen::rust::RustBridgeGeneratorConfig,
}

#[derive(Clone, Debug, Default)]
pub struct BridgeSdks {
    targets: BTreeMap<(GuestLanguage, BridgeMode), BridgeSdkTargets>,
}

#[derive(Clone, Debug)]
pub struct BridgeSdkTargets {
    pub agents: app_raw::LenientTokenList,
    pub tools: Option<app_raw::LenientTokenList>,
    pub output_dir: Option<PathBuf>,
    pub generator_config: BridgeGeneratorConfig,
}

#[derive(Clone, Debug, Default)]
pub enum BridgeGeneratorConfig {
    #[default]
    None,
    Rust(crate::bridge_gen::rust::RustBridgeGeneratorConfig),
}

impl BridgeGeneratorConfig {
    pub fn rust(&self) -> Option<&crate::bridge_gen::rust::RustBridgeGeneratorConfig> {
        match self {
            Self::None => None,
            Self::Rust(config) => Some(config),
        }
    }

    fn is_configured(&self) -> bool {
        self.rust().is_some_and(|config| config.is_configured())
    }
}

impl BridgeSdks {
    pub fn get(&self, language: GuestLanguage, mode: BridgeMode) -> Option<&BridgeSdkTargets> {
        self.targets.get(&(language, mode))
    }

    pub fn for_all_used_modes(
        &self,
    ) -> impl Iterator<Item = (GuestLanguage, BridgeMode, &BridgeSdkTargets)> {
        self.targets
            .iter()
            .filter_map(|((language, mode), targets)| {
                (!targets.agents.is_empty()
                    || targets
                        .tools
                        .as_ref()
                        .is_some_and(|tools| !tools.is_empty()))
                .then_some((*language, *mode, targets))
            })
    }

    fn from_raw(
        raw: app_raw::BridgeSdks,
        source_dir: &Path,
        validation: &mut ValidationBuilder,
    ) -> Self {
        let mut result = Self::default();
        for (language, targets) in [
            (GuestLanguage::TypeScript, raw.ts),
            (GuestLanguage::Effect, raw.effect),
            (GuestLanguage::Scala, raw.scala),
            (GuestLanguage::MoonBit, raw.moonbit),
            (GuestLanguage::Go, raw.go),
        ] {
            let Some(targets) = targets else {
                continue;
            };
            if let Some(external) = targets.external {
                result.add_targets(
                    language,
                    BridgeMode::External,
                    external.agents,
                    None,
                    external.output_dir,
                    BridgeGeneratorConfig::None,
                    source_dir,
                    validation,
                );
            }
            if let Some(internal) = targets.internal {
                result.add_targets(
                    language,
                    BridgeMode::Guest,
                    internal.agents,
                    Some(internal.tools),
                    internal.output_dir,
                    BridgeGeneratorConfig::None,
                    source_dir,
                    validation,
                );
            }
        }

        if let Some(targets) = raw.rust {
            if let Some(external) = targets.external {
                let config = result.normalize_rust_config(
                    &external.additional_derives,
                    external.additional_dependencies,
                    source_dir,
                    BridgeMode::External,
                    validation,
                );
                result.add_targets(
                    GuestLanguage::Rust,
                    BridgeMode::External,
                    external.common.agents,
                    None,
                    external.common.output_dir,
                    BridgeGeneratorConfig::Rust(config),
                    source_dir,
                    validation,
                );
            }
            if let Some(internal) = targets.internal {
                let config = result.normalize_rust_config(
                    &internal.additional_derives,
                    internal.additional_dependencies,
                    source_dir,
                    BridgeMode::Guest,
                    validation,
                );
                result.add_targets(
                    GuestLanguage::Rust,
                    BridgeMode::Guest,
                    internal.common.agents,
                    Some(internal.common.tools),
                    internal.common.output_dir,
                    BridgeGeneratorConfig::Rust(config),
                    source_dir,
                    validation,
                );
            }
        }

        result
    }

    fn normalize_rust_config(
        &self,
        derive_rules: &[String],
        dependencies: BTreeMap<String, app_raw::RustBridgeDependency>,
        source_dir: &Path,
        mode: BridgeMode,
        validation: &mut ValidationBuilder,
    ) -> crate::bridge_gen::rust::RustBridgeGeneratorConfig {
        match crate::bridge_gen::rust::RustBridgeGeneratorConfig::from_manifest(
            derive_rules,
            dependencies,
            source_dir,
        ) {
            Ok(config) => config,
            Err(error) => {
                validation.with_context(
                    vec![
                        ("bridge SDK language", GuestLanguage::Rust.to_string()),
                        ("bridge SDK mode", mode.to_string()),
                    ],
                    |validation| validation.add_error(format!("{error:#}")),
                );
                Default::default()
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_targets(
        &mut self,
        language: GuestLanguage,
        mode: BridgeMode,
        agents: app_raw::LenientTokenList,
        tools: Option<app_raw::LenientTokenList>,
        output_dir: Option<String>,
        generator_config: BridgeGeneratorConfig,
        source_dir: &Path,
        validation: &mut ValidationBuilder,
    ) {
        let agent_targets = agents.clone().into_vec();
        let non_unique_targets = agent_targets
            .iter()
            .counts()
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .collect::<Vec<_>>();

        validation.with_context(
            vec![
                ("bridge SDK language", language.to_string()),
                ("bridge SDK mode", mode.to_string()),
            ],
            |validation| {
                if !non_unique_targets.is_empty() {
                    validation.add_error(format!(
                        "Duplicated bridge SDK agent targets: {}",
                        non_unique_targets
                            .iter()
                            .map(|(target, _)| target.log_color_error_highlight())
                            .join(", ")
                    ));
                }
                if agent_targets.len() > 1 && agent_targets.iter().any(|target| target == "*") {
                    validation.add_warn(format!(
                        "Including \"*\" as language target will match all agents, no need for adding other targets: {}",
                        agent_targets
                            .iter()
                            .map(|target| target.log_color_highlight())
                            .join(", ")
                    ));
                }
                if generator_config.is_configured() && agents.is_empty() {
                    validation.add_error(format!(
                        "Rust {} bridge additionalDerives/additionalDependencies require an agent selection",
                        match mode {
                            BridgeMode::External => "external",
                            BridgeMode::Guest => "internal",
                        }
                    ));
                }
                if !agents.is_empty()
                    && let Some(error) = BridgeSdkTargetKind::Agent.support_error(mode, language)
                {
                    validation.add_error(error);
                }
                if tools.as_ref().is_some_and(|tools| !tools.is_empty())
                    && let Some(error) = BridgeSdkTargetKind::Tool.support_error(mode, language)
                {
                    validation.add_error(error);
                }
            },
        );

        self.targets.insert(
            (language, mode),
            BridgeSdkTargets {
                agents,
                tools,
                output_dir: output_dir.map(|output_dir| {
                    fs::absolute_lexical_path_from_base_dir(Path::new(&output_dir), source_dir)
                }),
                generator_config,
            },
        );
    }
}

pub fn includes_from_yaml_file(source: &Path) -> Vec<String> {
    manifest_metadata_from_yaml_file(source).includes
}

pub fn manifest_metadata_from_yaml_file(source: &Path) -> app_raw::ApplicationMetadata {
    fs::read_to_string(source)
        .ok()
        .and_then(|source| app_raw::ApplicationMetadata::from_yaml_str(source.as_str()).ok())
        .unwrap_or_default()
}

/// The default tools that an environment uses: all of them when it selects none or `"*"`,
/// otherwise the ones that it names.
fn selected_default_tools<'a>(
    selection: Option<&app_raw::ManifestDefaultTools>,
    default_tools: &'a [golem_common::model::tool::DefaultTool],
) -> Vec<&'a golem_common::model::tool::DefaultTool> {
    match selection {
        None | Some(app_raw::ManifestDefaultTools::All(_)) => default_tools.iter().collect(),
        Some(app_raw::ManifestDefaultTools::Names(names)) => default_tools
            .iter()
            .filter(|tool| names.iter().any(|name| name == tool.name))
            .collect(),
    }
}

/// The names in a selection of default tools that are not default tools.
fn unknown_default_tool_names<'a>(
    selection: Option<&'a app_raw::ManifestDefaultTools>,
    default_tools: &[golem_common::model::tool::DefaultTool],
) -> Vec<&'a str> {
    match selection {
        Some(app_raw::ManifestDefaultTools::Names(names)) => names
            .iter()
            .map(String::as_str)
            .filter(|name| !default_tools.iter().any(|tool| tool.name == *name))
            .collect(),
        _ => Vec::new(),
    }
}

#[derive(Clone, Debug)]
pub struct WithSource<T> {
    pub source: PathBuf,
    pub value: T,
}

impl<T> WithSource<T> {
    pub fn new(source: PathBuf, value: T) -> Self {
        Self { source, value }
    }
}

impl<T: Default> Default for WithSource<T> {
    fn default() -> Self {
        Self {
            source: Default::default(),
            value: T::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApplicationPreload {
    pub application_name: WithSource<ApplicationName>,
    pub environments: BTreeMap<EnvironmentName, app_raw::Environment>,
    pub local_server: Option<WithSource<app_raw::LocalServer>>,
    pub version: Option<WithSource<app_raw::AppVersionSource>>,
}

#[derive(Clone, Debug)]
pub struct ResolvedLocalServer {
    pub system_memory_override: Option<std::num::NonZeroU64>,
    pub router_addr: Option<String>,
    pub router_port: Option<u16>,
    pub custom_request_port: Option<u16>,
    pub mcp_port: Option<u16>,
    pub ports_file: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub agent_filesystem_root: Option<PathBuf>,
}

impl ResolvedLocalServer {
    pub fn from_raw_with_source(
        local_server: &WithSource<app_raw::LocalServer>,
        app_root_dir: &Path,
    ) -> Self {
        let base_dir = local_server.source.parent().unwrap_or(app_root_dir);
        Self::from_raw_with_base_dir(&local_server.value, base_dir)
    }

    pub fn from_raw_with_base_dir(local_server: &app_raw::LocalServer, base_dir: &Path) -> Self {
        Self {
            system_memory_override: local_server.system_memory_override,
            router_addr: local_server.router_addr.clone(),
            router_port: local_server.router_port,
            custom_request_port: local_server.custom_request_port,
            mcp_port: local_server.mcp_port,
            ports_file: local_server
                .ports_file
                .as_ref()
                .map(|path| fs::absolute_lexical_path_from_base_dir(path, base_dir)),
            data_dir: local_server
                .data_dir
                .as_ref()
                .map(|path| fs::absolute_lexical_path_from_base_dir(path, base_dir)),
            agent_filesystem_root: local_server
                .agent_filesystem_root
                .as_ref()
                .map(|path| fs::absolute_lexical_path_from_base_dir(path, base_dir)),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PackageAgentDefaults {
    pub agent: app_raw::Agent,
    pub origin: golem_common::model::component_metadata::ConfigPackageOrigin,
}

#[derive(Clone, Debug)]
pub struct Application {
    app_root_dir: PathBuf,

    // For template rendering
    app_root_dir_str: String,
    golem_temp_dir_str: String,
    cargo_workspace_mode: bool,
    development_roots: BTreeMap<PathBuf, (PathBuf, Option<String>)>,

    application_name: WithSource<ApplicationName>,
    environments: BTreeMap<EnvironmentName, app_raw::Environment>,
    environment_sources: BTreeMap<EnvironmentName, PathBuf>,
    deployment_domain_local_server: Option<WithSource<app_raw::LocalServer>>,
    component_preset_selector: ComponentPresetSelector,
    all_sources: BTreeSet<PathBuf>,
    declaration_sources: BTreeMap<Vec<String>, PathBuf>,
    components: BTreeMap<ComponentName, WithSource<(ComponentProperties, ResolvedComponentLayers)>>,
    agents: BTreeMap<AgentTypeName, WithSource<app_raw::Agent>>,
    pub(crate) package_agent_defaults: BTreeMap<AgentTypeName, WithSource<PackageAgentDefaults>>,
    tool_declarations: BTreeMap<ToolName, WithSource<app_raw::ToolDeclaration>>,
    // Default names initialize caller lists but never declare implementations.
    default_tools: BTreeSet<ToolName>,
    tool_middleware_declarations:
        BTreeMap<ToolMiddlewareName, WithSource<app_raw::ToolMiddlewareDeclaration>>,
    tool_releases: BTreeMap<EnvironmentName, WithSource<IndexMap<String, app_raw::PublishTool>>>,
    tool_middleware_releases:
        BTreeMap<EnvironmentName, WithSource<IndexMap<String, app_raw::PublishTool>>>,
    component_layer_store: Store<ComponentLayer>,
    custom_commands: HashMap<String, WithSource<Vec<app_raw::ExternalCommand>>>,
    clean: Vec<WithSource<String>>,
    http_api_deployments:
        BTreeMap<EnvironmentName, BTreeMap<Domain, WithSource<HttpApiDeploymentDeployProperties>>>,
    mcp_deployments:
        BTreeMap<EnvironmentName, BTreeMap<Domain, WithSource<McpDeploymentDeployProperties>>>,
    mcp_imports: BTreeMap<EnvironmentName, WithSource<Vec<app_raw::McpImport>>>,
    config_catalogs: BTreeMap<EnvironmentName, ConfigCatalogSources>,
    agent_secrets_defaults: BTreeMap<EnvironmentName, WithSource<app_raw::JsonObject>>,
    retry_policy_defaults:
        BTreeMap<EnvironmentName, BTreeMap<String, WithSource<DeploymentRetryPolicyDefault>>>,
    resource_definition_defaults:
        BTreeMap<EnvironmentName, BTreeMap<ResourceName, WithSource<ResourceDefinitionCreation>>>,
    bridge_sdks: WithSource<BridgeSdks>,
}

/// Resolves the cargo target directory for the cargo project rooted at `manifest_dir`.
///
/// The result is the value used for the `cargoTarget` template variable. Instead of
/// assuming `<manifest_dir>/target`, this asks cargo itself via `cargo metadata`, so it
/// honors `CARGO_TARGET_DIR`, `build.target-dir` in cargo config, and cargo wrapper
/// scripts that redirect the target directory. If cargo cannot be queried (no manifest,
/// cargo not installed, etc.) it falls back to the legacy `<manifest_dir>/target` location.
///
/// Results are memoized per `manifest_dir` for the lifetime of the process, since the
/// resolved target directory is stable for a given manifest.
fn resolve_cargo_target_dir(manifest_dir: &str) -> String {
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    if let Some(cached) = cache.lock().unwrap().get(manifest_dir) {
        return cached.clone();
    }

    let resolved = resolve_cargo_target_dir_uncached(manifest_dir);
    cache
        .lock()
        .unwrap()
        .insert(manifest_dir.to_string(), resolved.clone());
    resolved
}

fn resolve_cargo_target_dir_uncached(manifest_dir: &str) -> String {
    let fallback = || format!("{manifest_dir}/target");

    let manifest_path = Path::new(manifest_dir).join("Cargo.toml");
    if !manifest_path.exists() {
        return fallback();
    }

    // Run cargo through whatever `cargo` is on PATH (including wrapper scripts) with the
    // manifest's directory as the working directory, so wrappers that derive the target
    // directory from the current directory resolve it correctly.
    let output = std::process::Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .arg("--manifest-path")
        .arg(&manifest_path)
        .current_dir(manifest_dir)
        .output();

    match output {
        Ok(output) if output.status.success() => {
            match serde_json::from_slice::<JsonValue>(&output.stdout) {
                Ok(metadata) => metadata
                    .get("target_directory")
                    .and_then(|value| value.as_str())
                    .map(|value| value.to_string())
                    .unwrap_or_else(fallback),
                Err(_) => fallback(),
            }
        }
        _ => fallback(),
    }
}

impl Application {
    /// Returns the cargo manifest directory used to resolve the `cargoTarget` template
    /// variable for a component located at `component_dir`.
    ///
    /// For the consuming app's workspace, resolve from its root. For a development package,
    /// resolve from the component directory, where its Cargo build runs. The directory is only used to query
    /// cargo (see [`resolve_cargo_target_dir`]) lazily, when a template actually references
    /// `cargoTarget`.
    fn cargo_manifest_dir_for(&self, source: &Path, component_dir: &str) -> String {
        if self.cargo_workspace_mode && !self.development_roots.contains_key(source) {
            self.app_root_dir_str.clone()
        } else {
            component_dir.to_string()
        }
    }

    pub(crate) fn component_build_root(&self, name: &ComponentName) -> &Path {
        self.development_roots
            .get(self.component(name).source())
            .map(|(root, _)| root.as_path())
            .unwrap_or(&self.app_root_dir)
    }

    pub(crate) fn is_editable_manifest(&self, source: &Path) -> bool {
        self.all_sources.contains(source)
            && !self.development_roots.contains_key(source)
            && !source.starts_with(self.absolute_on_demand_common_dir())
    }

    pub fn preload_from_raw_apps(
        apps: &[app_raw::ApplicationWithSource],
    ) -> ValidatedResult<ApplicationPreload> {
        build_application_preload(apps)
    }

    /// Names of all component templates referenced by the raw applications, used for selecting
    /// the built-in templates that have to be loaded. Tool and tool middleware declarations are
    /// parsed leniently, as their errors are reported when the application is built.
    pub fn referenced_template_names_from_raw_apps(
        apps: &[app_raw::ApplicationWithSource],
    ) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for app in apps {
            let application = &app.application;
            for templates in application
                .component_templates
                .values()
                .map(|template| &template.templates)
                .chain(
                    application
                        .components
                        .values()
                        .map(|component| &component.templates),
                )
                .chain(application.agents.values().map(|agent| &agent.templates))
            {
                names.extend(templates.clone().into_vec());
            }

            let (tools, middlewares) = application.tools.clone().into_tools_and_middleware();
            for tool in tools.into_values() {
                if let Ok(declaration) = serde_json::from_value::<app_raw::ToolDeclaration>(tool) {
                    names.extend(declaration.templates.into_vec());
                }
            }
            if let Some(middlewares) = middlewares
                && let Ok(declarations) = serde_json::from_value::<
                    IndexMap<String, app_raw::ToolMiddlewareDeclaration>,
                >(middlewares)
            {
                for declaration in declarations.into_values() {
                    names.extend(declaration.templates.into_vec());
                }
            }
        }
        names
    }

    pub fn application_name(&self) -> &ApplicationName {
        &self.application_name.value
    }

    pub fn environment_name(&self) -> &EnvironmentName {
        &self.component_preset_selector.environment
    }

    pub fn environments(&self) -> &BTreeMap<EnvironmentName, app_raw::Environment> {
        &self.environments
    }

    pub fn app_root_dir(&self) -> &Path {
        &self.app_root_dir
    }

    pub fn from_raw_apps(
        root_dir: PathBuf,
        application_name: WithSource<ApplicationName>,
        environments: BTreeMap<EnvironmentName, app_raw::Environment>,
        local_server: Option<WithSource<app_raw::LocalServer>>,
        component_presets: ComponentPresetSelector,
        apps: Vec<app_raw::ApplicationWithSource>,
    ) -> ValidatedResult<Self> {
        build_application(
            root_dir,
            application_name,
            environments,
            local_server,
            component_presets,
            apps,
        )
    }

    pub fn all_sources(&self) -> &BTreeSet<PathBuf> {
        &self.all_sources
    }

    pub(crate) fn manifest_declaration_source(
        &self,
        section: &str,
        entries: &serde_yaml::Value,
    ) -> anyhow::Result<Option<&Path>> {
        let path = Self::manifest_declaration_path(section, entries)?;
        Ok(self.declaration_sources.get(&path).map(PathBuf::as_path))
    }

    fn manifest_declaration_path(
        section: &str,
        entries: &serde_yaml::Value,
    ) -> anyhow::Result<Vec<String>> {
        let mut path = vec![section.to_string()];
        if !app_raw::NAMED_DECLARATION_SECTIONS.contains(&section)
            && !app_raw::NESTED_DECLARATION_GROUPS
                .iter()
                .any(|(candidate, _)| *candidate == section)
        {
            return Ok(path);
        }
        let Some((name, value)) = entries.as_mapping().and_then(|map| map.iter().next()) else {
            return Ok(path);
        };
        let name = name.as_str().context("Expected a declaration name")?;
        path.push(name.to_string());
        if app_raw::NESTED_DECLARATION_GROUPS.contains(&(section, None))
            || app_raw::NESTED_DECLARATION_GROUPS.contains(&(section, Some(name)))
        {
            let (key, _) = value
                .as_mapping()
                .and_then(|map| map.iter().next())
                .context("Expected a declaration group")?;
            path.push(
                key.as_str()
                    .context("Expected a declaration group name")?
                    .to_string(),
            );
        }
        Ok(path)
    }

    pub(crate) fn set_package_tool_selector_sources(&mut self, sources: Vec<WithSource<String>>) {
        for WithSource { source, value } in sources {
            self.declaration_sources
                .insert(vec!["tools".into(), value], source);
        }
    }

    pub fn component_count(&self) -> usize {
        self.components.len()
    }

    pub fn component_names(&self) -> impl Iterator<Item = &ComponentName> {
        self.components.keys()
    }

    pub(crate) fn set_package_component_config_origins(
        &mut self,
        installed: &BTreeMap<ComponentName, golem_package::InstalledComponent>,
    ) {
        for (name, component) in &mut self.components {
            if let Some(installed) = installed.get(name) {
                for layer in &mut component.value.1.config_layers {
                    if layer.origin.file == component.source {
                        layer.origin.package = Some(
                            golem_common::model::component_metadata::ConfigPackageOrigin {
                                source: installed.package_metadata.source.clone(),
                                package_digest: installed.package_metadata.package_digest.clone(),
                            },
                        );
                    }
                }
            }
        }
    }

    pub fn has_any_component(&self) -> bool {
        !self.components.is_empty()
    }

    pub fn agent_ids(&self) -> impl Iterator<Item = &AgentTypeName> {
        self.agents.keys().chain(
            self.package_agent_defaults
                .keys()
                .filter(|name| !self.agents.contains_key(*name)),
        )
    }

    pub fn agent_declaration_source(&self, name: &AgentTypeName) -> Option<&Path> {
        self.agents
            .get(name)
            .map(|agent| agent.source.as_path())
            .or_else(|| {
                self.package_agent_defaults
                    .get(name)
                    .map(|agent| agent.source.as_path())
            })
    }

    pub fn tool_declarations(&self) -> &BTreeMap<ToolName, WithSource<app_raw::ToolDeclaration>> {
        &self.tool_declarations
    }

    pub fn tool_middleware_declarations(
        &self,
    ) -> &BTreeMap<ToolMiddlewareName, WithSource<app_raw::ToolMiddlewareDeclaration>> {
        &self.tool_middleware_declarations
    }

    /// Declaration-owned bindings, without caller reachability or ambient tool policy.
    pub fn environment_tool_bindings(&self) -> anyhow::Result<BTreeMap<String, ToolBindingState>> {
        self.tool_declarations
            .keys()
            .map(|name| Ok((name.to_string(), self.resolve_tool_binding(name)?)))
            .collect()
    }

    /// Declaration-owned bindings; native defaults do not synthesize bindings.
    pub fn deployed_environment_tool_bindings(
        &self,
        _native_default_tools: &BTreeSet<ToolName>,
    ) -> anyhow::Result<BTreeMap<String, ToolBindingState>> {
        self.environment_tool_bindings()
    }

    pub fn universal_tool_middleware(&self) -> Result<Vec<ToolMiddlewareInstallation>, String> {
        self.selected_environment()
            .tools
            .as_ref()
            .into_iter()
            .flat_map(|tools| tools.middleware.clone())
            .map(app_raw::ToolMiddlewareInstallation::into_common)
            .collect()
    }

    pub fn tool_compatibility_mode(
        &self,
    ) -> golem_common::schema::tool::compatibility::ToolCompatibilityMode {
        self.selected_environment()
            .deployment
            .as_ref()
            .map(app_raw::DeploymentOptions::tool_compatibility_mode)
            .unwrap_or_default()
    }

    pub fn selected_environment(&self) -> &app_raw::Environment {
        self.environments
            .get(self.environment_name())
            .expect("selected environment must exist")
    }

    pub fn selected_published_tools(&self) -> impl Iterator<Item = &str> {
        self.tool_releases
            .get(self.environment_name())
            .into_iter()
            .flat_map(|releases| releases.value.keys())
            .map(String::as_str)
    }

    pub fn selected_published_tools_source(&self) -> Option<&Path> {
        self.tool_releases
            .get(self.environment_name())
            .map(|releases| releases.source.as_path())
    }

    pub fn remote_release_references(
        &self,
    ) -> impl Iterator<Item = (&ToolName, &app_raw::RegistrySubject)> {
        self.tool_declarations
            .iter()
            .filter_map(|(name, declaration)| {
                declaration
                    .value
                    .release
                    .as_ref()
                    .map(|release| (name, release))
            })
    }

    /// Default tool names never imply registry releases.
    pub fn default_tool_release_references(
        &self,
    ) -> impl Iterator<Item = (&ToolName, &app_raw::RegistrySubject)> {
        std::iter::empty()
    }

    /// Initial default names that also name native tools, without declaring implementations.
    pub fn default_tools_with_a_native_tool(
        &self,
        native_tool_names: &BTreeSet<ToolName>,
    ) -> BTreeSet<ToolName> {
        self.default_tools
            .iter()
            .filter(|name| native_tool_names.contains(*name))
            .cloned()
            .collect()
    }

    /// Only explicit declarations contribute remote releases.
    pub fn deployed_remote_release_references(
        &self,
    ) -> impl Iterator<Item = (&ToolName, &app_raw::RegistrySubject)> {
        self.remote_release_references()
            .chain(self.default_tool_release_references())
    }

    /// Only explicit declarations register tools in a deployment.
    pub fn deployed_tool_declarations(
        &self,
        _native_default_tools: &BTreeSet<ToolName>,
    ) -> BTreeMap<ToolName, WithSource<app_raw::ToolDeclaration>> {
        self.tool_declarations.clone()
    }

    pub fn remote_release_reference(&self, name: &ToolName) -> Option<&app_raw::RegistrySubject> {
        self.tool_declarations
            .get(name)
            .and_then(|declaration| declaration.value.release.as_ref())
    }

    pub fn remote_tool_middleware_release_references(
        &self,
    ) -> impl Iterator<Item = (&ToolMiddlewareName, &app_raw::ToolMiddlewareRegistrySubject)> {
        self.tool_middleware_declarations
            .iter()
            .filter_map(|(name, declaration)| {
                declaration
                    .value
                    .release
                    .as_ref()
                    .map(|release| (name, release))
            })
    }

    pub fn selected_published_tool_middlewares(&self) -> impl Iterator<Item = &str> {
        self.tool_middleware_releases
            .get(self.environment_name())
            .into_iter()
            .flat_map(|releases| releases.value.keys())
            .map(String::as_str)
    }

    pub fn requires_remote_release_bridge_metadata(&self) -> bool {
        let remote_release_names = self
            .remote_release_references()
            .map(|(name, _)| name.as_str())
            .collect::<BTreeSet<_>>();
        self.bridge_sdks()
            .for_all_used_modes()
            .into_iter()
            .any(|(_, _, targets)| {
                let matchers = targets
                    .tools
                    .as_ref()
                    .map(|tools| tools.clone().into_set())
                    .unwrap_or_default();
                (matchers.contains("*") && !remote_release_names.is_empty())
                    || matchers
                        .iter()
                        .any(|matcher| remote_release_names.contains(matcher.as_str()))
            })
            || self.components.values().any(|component| {
                component.value.0.dependencies.iter().any(|dependency| {
                    matches!(
                        dependency,
                        ComponentDependency::Tool {
                            source: SubjectSource::RemoteRelease,
                            ..
                        }
                    )
                })
            })
    }

    pub fn requires_environment_tool_bridge_metadata(
        &self,
        selected: &BTreeSet<ComponentName>,
        include_manifest_bridge_requests: bool,
    ) -> bool {
        let requests =
            self.environment_tool_bridge_requests(selected, include_manifest_bridge_requests);
        requests.wildcard || !requests.names.is_empty()
    }

    pub fn environment_tool_bridge_requests(
        &self,
        selected: &BTreeSet<ComponentName>,
        include_manifest_bridge_requests: bool,
    ) -> EnvironmentToolBridgeRequests {
        let mut requests = EnvironmentToolBridgeRequests::default();
        let application_tool_names = self.known_application_tool_names();
        if include_manifest_bridge_requests {
            for (_, _, targets) in self.bridge_sdks().for_all_used_modes() {
                for matcher in targets
                    .tools
                    .as_ref()
                    .map(|tools| tools.clone().into_set())
                    .unwrap_or_default()
                {
                    if matcher == "*" {
                        requests.wildcard = true;
                    } else if !application_tool_names.contains(&matcher)
                        && !self.components.keys().any(|name| name.as_str() == matcher)
                    {
                        requests.names.insert(matcher);
                    }
                }
            }
        }
        let mut visited = BTreeSet::new();
        let mut pending = selected.iter().cloned().collect::<Vec<_>>();
        while let Some(name) = pending.pop() {
            if !visited.insert(name.clone()) {
                continue;
            }
            for dependency in &self.component(&name).properties().dependencies {
                if let ComponentDependency::Tool {
                    source: SubjectSource::EnvironmentTool,
                    tool_name,
                } = dependency
                {
                    requests.names.insert(tool_name.to_string());
                }
                if let Some(provider) = dependency.component_name() {
                    pending.push(provider.clone());
                }
            }
        }
        requests
    }

    pub fn known_application_tool_names(&self) -> BTreeSet<String> {
        self.tool_declarations
            .keys()
            .map(ToString::to_string)
            .chain(self.components.values().flat_map(|component| {
                component
                    .value
                    .0
                    .dependencies
                    .iter()
                    .filter_map(|dependency| match dependency {
                        ComponentDependency::Tool {
                            source: SubjectSource::Local { .. },
                            tool_name,
                        } => Some(tool_name.to_string()),
                        _ => None,
                    })
            }))
            .collect()
    }

    pub fn selected_environment_source(&self) -> Option<&Path> {
        self.environment_sources
            .get(self.environment_name())
            .map(PathBuf::as_path)
    }

    pub fn config_catalog(&self) -> Option<&ConfigCatalogSources> {
        self.config_catalogs.get(self.environment_name())
    }

    /// Resolve owner inputs only after its declaration schema is available.
    /// This does not provision resources or materialize runtime handles.
    pub fn resolve_config(
        &self,
        schema: &ConfigSchema,
        layers: &[ConfigLayer],
        code_origin: &ConfigOrigin,
    ) -> Result<Vec<ConfigFieldPlan>, ConfigError> {
        schema.resolve(
            self.config_catalogs
                .get(self.environment_name())
                .unwrap_or(&ConfigCatalogSources::default()),
            layers,
            code_origin,
        )
    }

    pub fn resolve_agents(
        &self,
        mapping: &BTreeMap<AgentTypeName, ComponentName>,
    ) -> anyhow::Result<Agents> {
        let mut resolved_by_type = BTreeMap::new();

        for (agent_type_name, component_name) in mapping {
            let component = self.component(component_name);
            let component_base = component.agent_base_properties();
            let component_tool_bindings = component.layer_properties().tool_bindings.clone_value();
            let (properties, layer_properties) = self
                .resolve_agent(
                    component_name,
                    agent_type_name,
                    component_base,
                    component_tool_bindings,
                )
                .with_context(|| {
                    format!(
                        "Failed to resolve agent '{}' for component '{}'",
                        agent_type_name.0,
                        component_name.as_str()
                    )
                })?;

            let source = self
                .agents
                .get(agent_type_name)
                .map(|agent| agent.source.clone())
                .unwrap_or_else(|| component.source().to_path_buf());

            resolved_by_type.insert(
                agent_type_name.clone(),
                ResolvedAgent {
                    component_name: component_name.clone(),
                    source,
                    properties,
                    layer_properties,
                },
            );
        }

        Ok(Agents { resolved_by_type })
    }

    fn resolve_agent(
        &self,
        component_name: &ComponentName,
        agent_type_name: &AgentTypeName,
        component_base: app_raw::AgentLayerProperties,
        component_tool_bindings: ToolBindingsProperty<AgentLayer>,
    ) -> anyhow::Result<(AgentProperties, ResolvedAgentLayers)> {
        let base_component_id = AgentLayerId::Component(component_name.clone());
        let mut agent_layer_store = Store::new();

        agent_layer_store
            .add_layer(AgentLayer {
                id: base_component_id.clone(),
                parents: vec![],
                source: self.component(component_name).source().to_path_buf(),
                properties: AgentLayerPropertiesKind::ComponentBase {
                    properties: Box::new(component_base),
                    tool_bindings: component_tool_bindings,
                    config_layers: self.component(component_name).config_layers().to_vec(),
                    config: self
                        .component(component_name)
                        .layer_properties()
                        .config
                        .clone(),
                    files: self
                        .component(component_name)
                        .resolved_layers()
                        .provision_files(),
                },
            })
            .map_err(|err| anyhow!(err.to_string()))
            .with_context(|| {
                format!(
                    "Failed to add base component agent layer '{}'",
                    base_component_id
                )
            })?;

        let base_id = if let Some(defaults) = self.package_agent_defaults.get(agent_type_name) {
            let id = AgentLayerId::AgentPackage(agent_type_name.clone());
            agent_layer_store
                .add_layer(AgentLayer {
                    id: id.clone(),
                    parents: vec![base_component_id],
                    source: defaults.source.clone(),
                    properties: AgentLayerPropertiesKind::Package {
                        properties: Box::new(defaults.value.agent.agent_layer_properties()),
                        origin: defaults.value.origin.clone(),
                    },
                })
                .map_err(|err| anyhow!(err.to_string()))?;
            id
        } else {
            base_component_id
        };

        let target_id = if let Some(WithSource {
            value: agent,
            source,
        }) = self.agents.get(agent_type_name)
        {
            let component = self.component(component_name);
            let template_apply_ctx = ComponentLayerApplyContext::new(
                Some(&self.application_name.value),
                Some(component_name.clone()),
                Some(self.app_root_dir_str.clone()),
                Some(self.golem_temp_dir_str.clone()),
                fs::path_to_str(component.component_dir())
                    .ok()
                    .map(|s| s.to_string()),
                fs::path_to_str(component.component_dir())
                    .ok()
                    .map(|component_dir| {
                        self.cargo_manifest_dir_for(component.source(), component_dir)
                    }),
            );

            let template_names = agent.templates.clone().into_vec();
            check_template_list_ancestry(
                &self.component_layer_store,
                &format!("agent {}", agent_type_name.0),
                &template_names,
            )?;

            let mut latest_parent_id = base_id;
            for template_name in template_names {
                let template_layer_id =
                    ComponentLayerId::TemplateCustomPresets(template_name.clone());
                let template_layer_props = self
                    .component_layer_store
                    .value(
                        &template_layer_id,
                        &self.component_preset_selector,
                        &template_apply_ctx,
                    )
                    .map_err(|err| anyhow!(err.to_string()))
                    .with_context(|| {
                        format!(
                            "Failed to resolve template layer '{}' for agent '{}'",
                            template_layer_id, agent_type_name.0
                        )
                    })?;

                let template_agent_props = app_raw::AgentLayerProperties {
                    config: template_layer_props.properties.config.value().clone(),
                    initial_card: template_layer_props.properties.initial_card.value().clone(),
                    env_merge_mode: None,
                    env: Some(template_layer_props.properties.env.value().clone()),
                    plugins_merge_mode: None,
                    plugins: Some(template_layer_props.properties.plugins.value().clone()),
                    files_merge_mode: None,
                    files: None,
                    tools: None,
                };

                let template_id =
                    AgentLayerId::AgentTemplate(agent_type_name.clone(), template_name);
                agent_layer_store
                    .add_layer(AgentLayer {
                        id: template_id.clone(),
                        parents: vec![latest_parent_id],
                        source: source.clone(),
                        properties: AgentLayerPropertiesKind::ComponentTemplate {
                            properties: Box::new(template_agent_props),
                            tool_bindings: template_layer_props.properties.tool_bindings.clone(),
                            config_layers: template_layer_props.config_layers.clone(),
                            files: template_layer_props.provision_files(),
                            config: template_layer_props.properties.config,
                        },
                    })
                    .map_err(|err| anyhow!(err.to_string()))
                    .with_context(|| {
                        format!("Failed to add agent template layer '{}'", template_id)
                    })?;

                latest_parent_id = template_id;
            }

            let partitioned = PartitionedPresets::new(agent.presets.clone(), |preset| {
                (preset.default, preset.into_agent_layer_properties())
            });

            let common_id = AgentLayerId::AgentCommon(agent_type_name.clone());
            agent_layer_store
                .add_layer(AgentLayer {
                    id: common_id.clone(),
                    parents: vec![latest_parent_id],
                    source: source.clone(),
                    properties: AgentLayerPropertiesKind::Common(Box::new(
                        agent.agent_layer_properties(),
                    )),
                })
                .map_err(|err| anyhow!(err.to_string()))
                .with_context(|| format!("Failed to add agent common layer '{}'", common_id))?;

            let env_id = AgentLayerId::AgentEnvironmentPresets(agent_type_name.clone());
            agent_layer_store
                .add_layer(AgentLayer {
                    id: env_id.clone(),
                    parents: vec![common_id],
                    source: source.clone(),
                    properties: if partitioned.env_presets.is_empty() {
                        AgentLayerPropertiesKind::Empty
                    } else {
                        AgentLayerPropertiesKind::Presets {
                            presets: partitioned.env_presets,
                            default_preset: EMPTY_STR.to_string(),
                        }
                    },
                })
                .map_err(|err| anyhow!(err.to_string()))
                .with_context(|| {
                    format!("Failed to add agent environment preset layer '{}'", env_id)
                })?;

            let custom_id = AgentLayerId::AgentCustomPresets(agent_type_name.clone());
            agent_layer_store
                .add_layer(AgentLayer {
                    id: custom_id.clone(),
                    parents: vec![env_id],
                    source: source.clone(),
                    properties: match partitioned.default_custom_preset {
                        Some(default_custom_preset) => AgentLayerPropertiesKind::Presets {
                            presets: partitioned.custom_presets,
                            default_preset: default_custom_preset,
                        },
                        None => AgentLayerPropertiesKind::Empty,
                    },
                })
                .map_err(|err| anyhow!(err.to_string()))
                .with_context(|| {
                    format!("Failed to add agent custom preset layer '{}'", custom_id)
                })?;

            custom_id
        } else {
            base_id
        };

        let resolved = ResolvedAgentLayers::from_store(
            &target_id,
            &self.component_preset_selector,
            &agent_layer_store,
        )
        .map_err(|err| anyhow!(err))
        .with_context(|| format!("Failed to resolve final agent layer '{}'", target_id))?;

        Ok((
            AgentProperties::from_resolved(&resolved.properties),
            resolved,
        ))
    }

    pub fn resolve_tool_provision(
        &self,
        tool_name: &ToolName,
        component_name: &ComponentName,
    ) -> anyhow::Result<ResolvedToolProvision> {
        self.resolve_tool_provision_with_component(tool_name, Some(component_name), None)
    }

    pub fn resolve_tool_binding(&self, tool_name: &ToolName) -> anyhow::Result<ToolBindingState> {
        let Some(declaration) = self.tool_declarations.get(tool_name) else {
            return Ok(ToolBindingState::from_binding(Default::default()));
        };
        let mut binding = ToolBindingState::from_binding(declaration.value.binding.clone());
        let presets = PartitionedPresets::for_tool(declaration.value.presets.clone());
        if let Some(environment) = presets.env_presets.get(&self.environment_name().0) {
            binding.apply(environment.binding.clone());
        }
        let selected = self
            .component_preset_selector
            .presets
            .iter()
            .filter_map(|name| presets.custom_presets.get(&name.0))
            .collect::<Vec<_>>();
        if selected.is_empty() {
            if let Some(default) = presets
                .default_custom_preset
                .as_ref()
                .and_then(|name| presets.custom_presets.get(name))
            {
                binding.apply(default.binding.clone());
            }
        } else {
            for preset in selected {
                binding.apply(preset.binding.clone());
            }
        }
        Ok(binding)
    }

    pub fn resolve_remote_tool_provision(
        &self,
        tool_name: &ToolName,
    ) -> anyhow::Result<ResolvedToolProvision> {
        self.resolve_tool_provision_with_component(tool_name, None, None)
    }

    pub fn resolve_tool_middleware_provision(
        &self,
        middleware_name: &ToolMiddlewareName,
        component_name: Option<&ComponentName>,
    ) -> anyhow::Result<ResolvedToolProvision> {
        let declaration = self
            .tool_middleware_declarations
            .get(middleware_name)
            .with_context(|| format!("Tool middleware '{middleware_name}' is not declared"))?;
        let tool_name = ToolName::try_from(middleware_name.as_str()).map_err(anyhow::Error::msg)?;
        let properties = declaration.value.tool_layer_properties();
        let tool_declaration = WithSource::new(
            declaration.source.clone(),
            app_raw::ToolDeclaration {
                component: declaration.value.component.clone(),
                tool: None,
                binding: Default::default(),
                initial_card: None,
                release: None,
                templates: declaration.value.templates.clone(),
                config: properties.config,
                env_merge_mode: properties.env_merge_mode,
                env: properties.env,
                plugins_merge_mode: properties.plugins_merge_mode,
                plugins: properties.plugins,
                files_merge_mode: properties.files_merge_mode,
                files: properties.files,
                presets: declaration.value.presets.clone(),
            },
        );
        self.resolve_tool_provision_with_component(
            &tool_name,
            component_name,
            Some(&tool_declaration),
        )
    }

    fn resolve_tool_provision_with_component(
        &self,
        tool_name: &ToolName,
        component_name: Option<&ComponentName>,
        declaration_override: Option<&WithSource<app_raw::ToolDeclaration>>,
    ) -> anyhow::Result<ResolvedToolProvision> {
        let implicit_declaration = component_name.map(|_| {
            WithSource::new(
                self.application_name.source.clone(),
                app_raw::ToolDeclaration::default(),
            )
        });
        let declaration = declaration_override
            .or_else(|| self.tool_declarations.get(tool_name))
            .or(implicit_declaration.as_ref())
            .with_context(|| format!("Tool '{}' is not declared", tool_name))?;
        let component_name =
            if declaration_override.is_none() && !self.tool_declarations.contains_key(tool_name) {
                None
            } else {
                component_name
            };
        let mut source_path = vec!["tools".to_owned()];
        if declaration_override.is_some() {
            source_path.push("middleware".into());
        }
        source_path.push(tool_name.to_string());
        let mut store = Store::new();

        let (mut latest_parent, template_apply_context) = match component_name {
            Some(component_name) => {
                let component = self.component(component_name);
                let component_id = ToolLayerId::Component(component_name.clone());
                store
                    .add_layer(ToolLayer {
                        id: component_id.clone(),
                        parents: Vec::new(),
                        properties: ToolLayerPropertiesKind::Common(Box::new(
                            component.tool_base_layer(),
                        )),
                    })
                    .map_err(|error| anyhow!(error.to_string()))?;
                (
                    Some(component_id),
                    ComponentLayerApplyContext::new(
                        Some(&self.application_name.value),
                        Some(component_name.clone()),
                        Some(self.app_root_dir_str.clone()),
                        Some(self.golem_temp_dir_str.clone()),
                        fs::path_to_str(component.component_dir())
                            .ok()
                            .map(str::to_string),
                        fs::path_to_str(component.component_dir())
                            .ok()
                            .map(|component_dir| {
                                self.cargo_manifest_dir_for(component.source(), component_dir)
                            }),
                    ),
                )
            }
            None => (
                None,
                ComponentLayerApplyContext::new(
                    Some(&self.application_name.value),
                    None,
                    Some(self.app_root_dir_str.clone()),
                    Some(self.golem_temp_dir_str.clone()),
                    None,
                    None,
                ),
            ),
        };

        let template_names = declaration.value.templates.clone().into_vec();
        check_template_list_ancestry(
            &self.component_layer_store,
            &format!("tool {tool_name}"),
            &template_names,
        )?;

        for template_name in template_names {
            let component_template_id =
                ComponentLayerId::TemplateCustomPresets(template_name.clone());
            let template = self
                .component_layer_store
                .value(
                    &component_template_id,
                    &self.component_preset_selector,
                    &template_apply_context,
                )
                .map_err(|error| anyhow!(error.to_string()))
                .with_context(|| {
                    format!(
                        "Failed to resolve template '{}' for tool '{}'",
                        template_name, tool_name
                    )
                })?;
            let id = ToolLayerId::ToolTemplate(tool_name.clone(), template_name);
            store
                .add_layer(ToolLayer {
                    id: id.clone(),
                    parents: latest_parent.into_iter().collect(),
                    properties: ToolLayerPropertiesKind::Common(Box::new(
                        ToolLayerInput::from_component_properties(&template),
                    )),
                })
                .map_err(|error| anyhow!(error.to_string()))?;
            latest_parent = Some(id);
        }

        let common_id = ToolLayerId::ToolCommon(tool_name.clone());
        store
            .add_layer(ToolLayer {
                id: common_id.clone(),
                parents: latest_parent.into_iter().collect(),
                properties: ToolLayerPropertiesKind::Common(Box::new(ToolLayerInput::from_raw(
                    declaration.value.tool_layer_properties(),
                    &declaration.source,
                    &source_path,
                ))),
            })
            .map_err(|error| anyhow!(error.to_string()))?;

        let presets = PartitionedPresets::for_tool(declaration.value.presets.clone());
        let environment_id = ToolLayerId::ToolEnvironmentPresets(tool_name.clone());
        store
            .add_layer(ToolLayer {
                id: environment_id.clone(),
                parents: vec![common_id],
                properties: if presets.env_presets.is_empty() {
                    ToolLayerPropertiesKind::Empty
                } else {
                    ToolLayerPropertiesKind::Presets {
                        presets: ToolLayerInput::from_raw_presets(
                            presets.env_presets,
                            &declaration.source,
                            &source_path,
                            APP_ENV_PRESET_PREFIX,
                        ),
                        default_preset: EMPTY_STR.to_string(),
                    }
                },
            })
            .map_err(|error| anyhow!(error.to_string()))?;

        let custom_id = ToolLayerId::ToolCustomPresets(tool_name.clone());
        store
            .add_layer(ToolLayer {
                id: custom_id.clone(),
                parents: vec![environment_id],
                properties: match presets.default_custom_preset {
                    Some(default_preset) => ToolLayerPropertiesKind::Presets {
                        presets: ToolLayerInput::from_raw_presets(
                            presets.custom_presets,
                            &declaration.source,
                            &source_path,
                            "",
                        ),
                        default_preset,
                    },
                    None => ToolLayerPropertiesKind::Empty,
                },
            })
            .map_err(|error| anyhow!(error.to_string()))?;

        let layer_properties = store
            .value(&custom_id, &self.component_preset_selector, &())
            .map_err(|error| anyhow!(error.to_string()))
            .with_context(|| format!("Failed to resolve provision for tool '{tool_name}'"))?;

        Ok(ResolvedToolProvision {
            source: declaration.source.clone(),
            properties: ToolProvisionProperties::from_resolved(&layer_properties.properties),
            layer_properties,
        })
    }

    pub fn contains_component(&self, component_name: &ComponentName) -> bool {
        self.components.contains_key(component_name)
    }

    pub fn common_custom_commands(
        &self,
    ) -> &HashMap<String, WithSource<Vec<app_raw::ExternalCommand>>> {
        &self.custom_commands
    }

    pub fn common_clean(&self) -> &Vec<WithSource<String>> {
        &self.clean
    }

    pub fn all_custom_commands(&self) -> BTreeSet<String> {
        let mut custom_commands = BTreeSet::new();
        custom_commands.extend(self.component_names().flat_map(|component_name| {
            self.component(component_name)
                .custom_commands()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        }));
        custom_commands.extend(self.custom_commands.keys().cloned());
        custom_commands
    }

    pub fn on_demand_common_dir() -> PathBuf {
        Path::new(TEMP_DIR).join("common")
    }

    pub fn on_demand_common_dir_for_language(language: GuestLanguage) -> PathBuf {
        Self::on_demand_common_dir().join(language.id())
    }

    pub fn temp_dir(&self) -> &Path {
        Path::new(TEMP_DIR)
    }

    pub(crate) fn absolute_temp_dir(&self) -> PathBuf {
        self.app_root_dir().join(self.temp_dir())
    }

    pub(crate) fn absolute_on_demand_common_dir(&self) -> PathBuf {
        fs::absolute_lexical_path_from_base_dir(&Self::on_demand_common_dir(), self.app_root_dir())
    }

    pub(crate) fn operation_lock_path(&self) -> PathBuf {
        Self::operation_lock_path_for(self.app_root_dir())
    }

    pub(crate) fn operation_lock_path_for(app_root: &Path) -> PathBuf {
        app_root.join(TEMP_DIR).join("operation.lock")
    }

    pub(crate) fn package_preparation_dir(app_root: &Path) -> PathBuf {
        app_root.join(TEMP_DIR).join("package-unpack")
    }

    pub(crate) fn task_result_marker_dir_for(app_root: &Path) -> PathBuf {
        app_root.join(TEMP_DIR).join("task-results")
    }

    pub fn build_size_history(&self) -> PathBuf {
        self.absolute_temp_dir().join("build-sizes.json")
    }

    pub fn build_size_cache_dir(&self) -> PathBuf {
        self.absolute_temp_dir().join("build-size-cache")
    }

    pub fn task_result_marker_dir(&self) -> PathBuf {
        Self::task_result_marker_dir_for(Path::new(""))
    }

    pub fn deployment_agent_secret_defaults(
        &self,
        environment: &EnvironmentName,
    ) -> Option<WithSource<app_raw::JsonObject>> {
        self.agent_secrets_defaults.get(environment).cloned()
    }

    pub fn deployment_retry_policy_defaults(
        &self,
        environment: &EnvironmentName,
    ) -> Vec<DeploymentRetryPolicyDefault> {
        self.retry_policy_defaults
            .get(environment)
            .map(|defaults_by_name| {
                defaults_by_name
                    .values()
                    .map(|default| default.value.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn resource_definition_defaults(
        &self,
        environment: &EnvironmentName,
    ) -> Vec<ResourceDefinitionCreation> {
        self.resource_definition_defaults
            .get(environment)
            .map(|defaults_by_name| {
                defaults_by_name
                    .values()
                    .map(|with_source| with_source.value.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn bridge_sdks(&self) -> &BridgeSdks {
        &self.bridge_sdks.value
    }

    pub fn bridge_sdks_source(&self) -> &Path {
        &self.bridge_sdks.source
    }

    pub fn bridge_sdk_dir(
        &self,
        agent_type_name: &AgentTypeName,
        language: GuestLanguage,
        mode: BridgeMode,
    ) -> PathBuf {
        let output_dir = self
            .bridge_sdks
            .value
            .get(language, mode)
            .and_then(|targets| targets.output_dir.as_ref());

        match output_dir {
            Some(output_dir) => {
                output_dir.join(bridge_client_directory_name(agent_type_name, mode))
            }
            None => match mode {
                BridgeMode::External => {
                    self.temp_dir().join("bridge-sdk").join(language.id()).join(
                        bridge_client_directory_name(agent_type_name, BridgeMode::External),
                    )
                }
                BridgeMode::Guest => self.dependency_bridge_sdk_dir(agent_type_name, language),
            },
        }
    }

    pub fn dependency_bridge_sdk_dir(
        &self,
        agent_type_name: &AgentTypeName,
        language: GuestLanguage,
    ) -> PathBuf {
        self.temp_dir()
            .join("bridge-sdk")
            .join(language.id())
            .join(BridgeMode::Guest.id())
            .join(bridge_client_directory_name(
                agent_type_name,
                BridgeMode::Guest,
            ))
    }

    fn dependency_tool_bridge_sdk_dir_base(&self, language: GuestLanguage) -> PathBuf {
        self.temp_dir()
            .join("bridge-sdk")
            .join(language.id())
            .join(BridgeMode::Guest.id())
    }

    pub fn tool_bridge_sdk_dir(&self, tool_name: &str, language: GuestLanguage) -> PathBuf {
        let output_dir = self
            .bridge_sdks
            .value
            .get(language, BridgeMode::Guest)
            .and_then(|targets| targets.output_dir.as_ref());

        match output_dir {
            Some(output_dir) => output_dir.join(tool_bridge_client_directory_name(tool_name)),
            None => self.dependency_tool_bridge_sdk_dir(tool_name, language),
        }
    }

    pub fn dependency_tool_bridge_sdk_dir(
        &self,
        tool_name: &str,
        language: GuestLanguage,
    ) -> PathBuf {
        self.dependency_tool_bridge_sdk_dir_base(language)
            .join(tool_bridge_client_directory_name(tool_name))
    }

    pub fn repl_root_dir(&self, language: GuestLanguage) -> PathBuf {
        self.temp_dir().join("repl").join(language.id())
    }

    pub fn repl_root_bridge_sdk_dir(&self, language: GuestLanguage) -> PathBuf {
        self.repl_root_dir(language).join("bridge-sdk")
    }

    pub fn repl_metadata_json(&self, language: GuestLanguage) -> PathBuf {
        self.repl_root_dir(language).join("repl-metadata.json")
    }

    pub fn repl_cli_commands_metadata_json(&self, language: GuestLanguage) -> PathBuf {
        self.repl_root_dir(language)
            .join("repl-cli-commands-metadata.json")
    }

    pub fn repl_history_file(&self, language: ReplLanguage) -> PathBuf {
        self.temp_dir()
            .join("repl-history")
            .join(language.id())
            .join(".repl_history")
    }

    pub fn component<'a>(&'a self, component_name: &'a ComponentName) -> Component<'a> {
        Component {
            component_name,
            temp_dir: self.temp_dir(),
            properties: self
                .components
                .get(component_name)
                .unwrap_or_else(|| panic!("Component not found: {component_name}")),
        }
    }

    pub fn http_api_deployments(
        &self,
        environment: &EnvironmentName,
    ) -> Option<&BTreeMap<Domain, WithSource<HttpApiDeploymentDeployProperties>>> {
        self.http_api_deployments.get(environment)
    }

    pub(crate) fn http_api_deployment_for(
        &self,
        validation: &mut ValidationBuilder,
        environment: &EnvironmentName,
        deployment: &app_raw::HttpApiDeployment,
        source: &Path,
    ) -> anyhow::Result<Option<app_raw::HttpApiDeployment>> {
        let Some(deployments) = self.http_api_deployments(environment) else {
            return Ok(None);
        };
        let mut resolve_domain = |declaration: &app_raw::HttpApiDeployment, source: &Path| {
            app_builder::resolve_http_api_domain(
                validation,
                declaration,
                environment,
                self.environments.get(environment),
                self.deployment_domain_local_server.as_ref(),
                source,
            )
        };
        let Some(domain) = resolve_domain(deployment, source) else {
            return Ok(None);
        };
        let Some(existing) = deployments.get(&domain) else {
            return Ok(None);
        };

        let raw = app_raw::ApplicationWithSource::from_yaml_file(&existing.source)?;
        for declaration in raw
            .application
            .http_api
            .into_iter()
            .flat_map(|mut api| api.deployments.shift_remove(environment))
            .flatten()
        {
            let Some(existing_domain) = resolve_domain(&declaration, &existing.source) else {
                return Ok(None);
            };
            if existing_domain == domain {
                return Ok(Some(declaration));
            }
        }

        Err(anyhow!(
            "Cannot find HTTP deployment {} in {}",
            domain.0,
            existing.source.display()
        ))
    }

    pub fn mcp_deployments(
        &self,
        environment: &EnvironmentName,
    ) -> Option<&BTreeMap<Domain, WithSource<McpDeploymentDeployProperties>>> {
        self.mcp_deployments.get(environment)
    }

    pub(crate) fn http_api_deployment_domains(&self) -> impl Iterator<Item = &Domain> {
        self.http_api_deployments.values().flat_map(BTreeMap::keys)
    }

    pub(crate) fn mcp_deployment_domains(&self) -> impl Iterator<Item = &Domain> {
        self.mcp_deployments.values().flat_map(BTreeMap::keys)
    }

    pub fn mcp_imports(&self, environment: &EnvironmentName) -> Option<&Vec<app_raw::McpImport>> {
        self.mcp_imports
            .get(environment)
            .map(|imports| &imports.value)
    }

    pub fn mcp_imports_source(&self, environment: &EnvironmentName) -> Option<&Path> {
        self.mcp_imports
            .get(environment)
            .map(|imports| imports.source.as_path())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentPresetName(pub String);

impl FromStr for ComponentPresetName {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        validate_lower_kebab_case_identifier("Component preset", s)?;
        Ok(Self(s.to_string()))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentPresetSelector {
    pub environment: EnvironmentName,
    pub presets: Vec<ComponentPresetName>,
}

impl ComponentPresetSelector {
    fn matching_presets<'a, T>(&self, presets: &'a IndexMap<String, T>) -> Vec<(&'a T, &'a str)> {
        self.presets
            .iter()
            .filter_map(|name| {
                presets
                    .get_key_value(&name.0)
                    .map(|(key, value)| (value, key.as_str()))
            })
            .collect()
    }
}

struct PartitionedPresets<T> {
    custom_presets: IndexMap<String, T>,
    default_custom_preset: Option<String>,
    env_presets: IndexMap<String, T>,
}

impl PartitionedPresets<ComponentLayerInput> {
    fn for_component(presets: IndexMap<String, app_raw::ComponentPreset>) -> Self {
        Self::new(presets, |preset| {
            let default = preset.default;
            let fast = preset.fast.is_some();
            let mut input: ComponentLayerInput = preset.into_component_layer_properties().into();
            input.fast = fast;
            (default, input)
        })
    }
}

impl PartitionedPresets<app_raw::ToolLayerProperties> {
    fn for_tool(presets: IndexMap<String, app_raw::ToolPreset>) -> Self {
        Self::new(presets, |preset| {
            (preset.default, preset.into_tool_layer_properties())
        })
    }
}

impl<T> PartitionedPresets<T> {
    fn new<P>(
        presets: IndexMap<String, P>,
        convert: impl Fn(P) -> (Option<app_raw::Marker>, T),
    ) -> Self {
        let mut default_custom_preset = None;
        let mut custom_presets = IndexMap::new();
        let mut env_presets = IndexMap::new();

        for (preset_name, preset) in presets {
            let (default, properties) = convert(preset);
            match preset_name.strip_prefix(APP_ENV_PRESET_PREFIX) {
                Some(env_name) => {
                    env_presets.insert(env_name.to_string(), properties);
                }
                None => {
                    if default.is_some() || default_custom_preset.is_none() {
                        default_custom_preset = Some(preset_name.clone());
                    }
                    custom_presets.insert(preset_name, properties);
                }
            }
        }

        Self {
            custom_presets,
            default_custom_preset,
            env_presets,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ComponentLayerId {
    TemplateCommon(String),
    TemplateEnvironmentPresets(String),
    TemplateCustomPresets(String),
    ComponentCommon(ComponentName),
    ComponentEnvironmentPresets(ComponentName),
    ComponentCustomPresets(ComponentName),
}

impl Display for ComponentLayerId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ComponentLayerId::TemplateCommon(template_name) => {
                write!(f, "template:{template_name}:common")
            }
            ComponentLayerId::TemplateEnvironmentPresets(template_name) => {
                write!(f, "template:{template_name}:environment-presets")
            }
            ComponentLayerId::TemplateCustomPresets(template_name) => {
                write!(f, "template:{template_name}:custom-presets")
            }
            ComponentLayerId::ComponentCommon(component_name) => {
                write!(f, "component:{component_name}:common")
            }
            ComponentLayerId::ComponentEnvironmentPresets(component_name) => {
                write!(f, "component:{component_name}:environment-presets")
            }
            ComponentLayerId::ComponentCustomPresets(component_name) => {
                write!(f, "component:{component_name}:custom-presets")
            }
        }
    }
}

impl ComponentLayerId {
    pub fn is_template(&self) -> bool {
        match self {
            ComponentLayerId::TemplateCommon(_)
            | ComponentLayerId::TemplateEnvironmentPresets(_)
            | ComponentLayerId::TemplateCustomPresets(_) => true,
            ComponentLayerId::ComponentCommon(_)
            | ComponentLayerId::ComponentEnvironmentPresets(_)
            | ComponentLayerId::ComponentCustomPresets(_) => false,
        }
    }

    pub fn is_environment_preset(&self) -> bool {
        match self {
            ComponentLayerId::TemplateEnvironmentPresets(_)
            | ComponentLayerId::ComponentEnvironmentPresets(_) => true,
            ComponentLayerId::TemplateCommon(_)
            | ComponentLayerId::TemplateCustomPresets(_)
            | ComponentLayerId::ComponentCommon(_)
            | ComponentLayerId::ComponentCustomPresets(_) => false,
        }
    }

    pub fn component_name(&self) -> Option<&ComponentName> {
        match self {
            ComponentLayerId::TemplateCommon(_)
            | ComponentLayerId::TemplateEnvironmentPresets(_)
            | ComponentLayerId::TemplateCustomPresets(_) => None,
            ComponentLayerId::ComponentCommon(component_name)
            | ComponentLayerId::ComponentEnvironmentPresets(component_name)
            | ComponentLayerId::ComponentCustomPresets(component_name) => Some(component_name),
        }
    }

    pub fn template_name(&self) -> Option<&str> {
        match self {
            ComponentLayerId::TemplateCommon(template_name)
            | ComponentLayerId::TemplateEnvironmentPresets(template_name)
            | ComponentLayerId::TemplateCustomPresets(template_name) => Some(template_name),
            ComponentLayerId::ComponentCommon(_)
            | ComponentLayerId::ComponentEnvironmentPresets(_)
            | ComponentLayerId::ComponentCustomPresets(_) => None,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            ComponentLayerId::TemplateCommon(template_name)
            | ComponentLayerId::TemplateEnvironmentPresets(template_name)
            | ComponentLayerId::TemplateCustomPresets(template_name) => template_name.as_str(),
            ComponentLayerId::ComponentCommon(component_name)
            | ComponentLayerId::ComponentEnvironmentPresets(component_name)
            | ComponentLayerId::ComponentCustomPresets(component_name) => component_name.as_str(),
        }
    }

    fn parent_ids_from_raw_template_references(
        parent_ids: app_raw::LenientTokenList,
    ) -> Vec<ComponentLayerId> {
        parent_ids
            .into_vec()
            .into_iter()
            .map(Self::TemplateCustomPresets)
            .collect()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentLayer {
    id: ComponentLayerId,
    parents: Vec<ComponentLayerId>,
    source: PathBuf,
    properties: ComponentLayerPropertiesKind,
}

#[derive(Debug, Clone, Serialize)]
enum ComponentLayerPropertiesKind {
    Empty,
    Common(Box<ComponentLayerInput>),
    Presets {
        presets: IndexMap<String, ComponentLayerInput>,
        default_preset: String,
    },
}

const EMPTY_STR: &str = "";

#[derive(Debug, Clone)]
pub struct ComponentLayerApplyContext {
    env: minijinja::Environment<'static>,
    component_name: Option<ComponentName>,
    app_root_dir: Option<String>,
    component_build_root_dir: Option<String>,
    golem_temp_dir: Option<String>,
    component_dir: Option<String>,
    component_dir_rel: Option<String>,
    cargo_manifest_dir: Option<String>,
    moonbit_build_package_path: Option<String>,
    moonbit_producer_name: Option<String>,
}

impl ComponentLayerApplyContext {
    pub fn new(
        application_name: Option<&ApplicationName>,
        component_name: Option<ComponentName>,
        app_root_dir: Option<String>,
        golem_temp_dir: Option<String>,
        component_dir: Option<String>,
        cargo_manifest_dir: Option<String>,
    ) -> Self {
        // Compute the component directory path relative to the app root, normalized
        // for portability (uses unix-style separators on Windows, avoids
        // canonicalization, and compares paths in their normalized form so that
        // surface differences like `./` or trailing slashes do not change the
        // outcome). The value is unavailable if either path is missing or the
        // component directory is not actually under the app root.
        let component_dir_rel = match (app_root_dir.as_deref(), component_dir.as_deref()) {
            (Some(app_root), Some(comp_dir)) => {
                let app_root = fs::normalize_for_comparison(std::path::Path::new(app_root));
                let comp_dir = fs::normalize_for_comparison(std::path::Path::new(comp_dir));
                Some(
                    fs::strip_prefix_or_err(&comp_dir, &app_root)
                        .ok()
                        .and_then(|rel| fs::path_to_unix_str(rel).ok())
                        .unwrap_or_default(),
                )
            }
            _ => None,
        };

        // Subpath, relative to `_build/wasm/<profile>/build/`, where `moon build`
        // emits the .wasm artifact for this component. `moon build` writes either
        // `<root_pkg>.wasm` for a root-level package or `<dir>/<last-segment>.wasm`
        // for a sub-package, where the package name is the last segment of the
        // package directory, not the whole directory path. The generated MoonBit
        // module has the application name, independently of the component namespace.
        let moonbit_build_package_path = match (component_dir_rel.as_deref(), application_name) {
            (Some(""), Some(name)) => Some(format!("{}.wasm", name.0)),
            (Some(rel), _) if !rel.is_empty() => {
                // `component_dir_rel` is always unix-separated, see above.
                let package_name = rel.rsplit('/').next().unwrap_or(rel);
                Some(format!("{rel}/{package_name}.wasm"))
            }
            _ => None,
        };

        Self {
            env: Self::new_template_env(),
            component_name,
            app_root_dir,
            component_build_root_dir: None,
            golem_temp_dir,
            component_dir,
            component_dir_rel,
            cargo_manifest_dir,
            moonbit_build_package_path,
            moonbit_producer_name: None,
        }
    }

    fn new_template_env() -> minijinja::Environment<'static> {
        let mut env = minijinja::Environment::new();
        env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);

        env.add_filter("to_snake_case", |str: &str| str.to_snake_case());

        env.add_filter("to_kebab_case", |str: &str| str.to_kebab_case());
        env.add_filter("to_lower_camel_case", |str: &str| str.to_lower_camel_case());
        env.add_filter("to_pascal_case", |str: &str| str.to_pascal_case());
        env.add_filter("to_shouty_kebab_case", |str: &str| {
            str.to_shouty_kebab_case()
        });
        env.add_filter("to_shouty_snake_case", |str: &str| {
            str.to_shouty_snake_case()
        });
        env.add_filter("to_snake_case", |str: &str| str.to_snake_case());
        env.add_filter("to_title_case", |str: &str| str.to_title_case());
        env.add_filter("to_train_case", |str: &str| str.to_train_case());
        env.add_filter("to_upper_camel_case", |str: &str| str.to_upper_camel_case());

        env
    }

    fn template_env(&self) -> &minijinja::Environment<'_> {
        &self.env
    }

    fn template_context(&self) -> minijinja::Value {
        minijinja::Value::from_object(ComponentLayerTemplateContext {
            component_name: self.component_name.as_ref().map(|name| name.0.clone()),
            app_root_dir: self.app_root_dir.clone(),
            component_build_root_dir: self.component_build_root_dir.clone(),
            golem_temp_dir: self.golem_temp_dir.clone(),
            component_dir: self.component_dir.clone(),
            component_dir_rel: self.component_dir_rel.clone(),
            cargo_manifest_dir: self.cargo_manifest_dir.clone(),
            moonbit_build_package_path: self.moonbit_build_package_path.clone(),
            moonbit_producer_name: self.moonbit_producer_name.clone(),
        })
    }
}

/// Lazy template context for [`ComponentLayerApplyContext`].
///
/// All values are resolved up-front except `cargoTarget`, which is only resolved
/// (by querying cargo, see [`resolve_cargo_target_dir`]) when a template actually
/// references it. This keeps cargo-free projects (e.g. TypeScript components whose
/// manifests never use `cargoTarget`) from requiring cargo to be installed.
#[derive(Debug)]
struct ComponentLayerTemplateContext {
    component_name: Option<String>,
    app_root_dir: Option<String>,
    component_build_root_dir: Option<String>,
    golem_temp_dir: Option<String>,
    component_dir: Option<String>,
    component_dir_rel: Option<String>,
    cargo_manifest_dir: Option<String>,
    moonbit_build_package_path: Option<String>,
    moonbit_producer_name: Option<String>,
}

impl minijinja::value::Object for ComponentLayerTemplateContext {
    fn get_value(self: &std::sync::Arc<Self>, key: &minijinja::Value) -> Option<minijinja::Value> {
        match key.as_str()? {
            "componentName" | "component_name" => {
                self.component_name.as_deref().map(minijinja::Value::from)
            }
            "appRootDir" => self.app_root_dir.as_deref().map(minijinja::Value::from),
            "componentBuildRootDir" => self
                .component_build_root_dir
                .as_deref()
                .or(self.app_root_dir.as_deref())
                .map(minijinja::Value::from),
            "golemTempDir" => self.golem_temp_dir.as_deref().map(minijinja::Value::from),
            "componentDir" => self.component_dir.as_deref().map(minijinja::Value::from),
            "componentDirRel" => self
                .component_dir_rel
                .as_deref()
                .map(minijinja::Value::from),
            "cargoTarget" => self
                .cargo_manifest_dir
                .as_deref()
                .map(|manifest_dir| minijinja::Value::from(resolve_cargo_target_dir(manifest_dir))),
            "moonbitBuildPackagePath" => self
                .moonbit_build_package_path
                .as_deref()
                .map(minijinja::Value::from),
            "moonbitProducerName" => self
                .moonbit_producer_name
                .as_deref()
                .map(minijinja::Value::from),
            _ => None,
        }
    }

    fn enumerate(self: &std::sync::Arc<Self>) -> minijinja::value::Enumerator {
        minijinja::value::Enumerator::Str(&[
            "componentName",
            "component_name",
            "appRootDir",
            "componentBuildRootDir",
            "golemTempDir",
            "componentDir",
            "componentDirRel",
            "cargoTarget",
            "moonbitBuildPackagePath",
            "moonbitProducerName",
        ])
    }
}

impl Layer for ComponentLayer {
    type Id = ComponentLayerId;
    type Value = ResolvedComponentLayers;
    type Selector = ComponentPresetSelector;
    type AppliedSelection = String;
    type ApplyContext = ComponentLayerApplyContext;
    type ApplyError = String;

    fn id(&self) -> &Self::Id {
        &self.id
    }

    fn parent_layers(&self) -> &[Self::Id] {
        self.parents.as_slice()
    }

    fn apply_onto_parent(
        &self,
        ctx: &Self::ApplyContext,
        selector: &Self::Selector,
        value: &mut Self::Value,
    ) -> Result<(), Self::ApplyError> {
        let ResolvedComponentLayers {
            properties: value,
            config_layers,
            node_http_routers_origin,
            file_sources,
        } = value;
        let (property_layers_to_apply, selection) = match &self.properties {
            ComponentLayerPropertiesKind::Empty => (vec![], None),
            ComponentLayerPropertiesKind::Common(properties) => {
                (vec![(properties.as_ref(), None)], None)
            }
            ComponentLayerPropertiesKind::Presets {
                presets,
                default_preset,
            } => {
                let select_default_preset = || {
                    let properties = presets.get(default_preset).ok_or_else(|| {
                        format!(
                            "Default preset '{}' for component layer '{}' not found!",
                            default_preset.log_color_highlight(),
                            self.id.to_string().log_color_highlight(),
                        )
                    })?;
                    Ok::<_, String>((
                        vec![(properties, Some(default_preset.clone()))],
                        Some(default_preset.clone()),
                    ))
                };

                if self.id.is_environment_preset() {
                    (
                        presets
                            .get(&selector.environment.0)
                            .into_iter()
                            .map(|properties| {
                                (
                                    properties,
                                    Some(format!("app-env:{}", selector.environment.0)),
                                )
                            })
                            .collect(),
                        Some(format!("app-env:{}", selector.environment.0)),
                    )
                } else {
                    let selected = selector.matching_presets(presets);
                    if selected.is_empty() {
                        select_default_preset()?
                    } else {
                        (
                            selected
                                .iter()
                                .map(|(properties, name)| (*properties, Some((*name).to_owned())))
                                .collect(),
                            Some(selected.iter().map(|(_, name)| *name).join(", ")),
                        )
                    }
                }
            }
        };
        let selection = selection.as_ref();
        let id = self.id();

        if !property_layers_to_apply.is_empty() {
            value.applied_layers.push((id.clone(), selection.cloned()))
        }

        for (input, preset) in property_layers_to_apply {
            if input.fast
                && let Some(preset) = &preset
            {
                value.fast_presets.insert(preset.clone());
            }
            let properties = &input.properties;
            let template_env = ctx.template_env();
            let template_ctx = self.id.is_template().then(|| ctx.template_context());
            let template_ctx = template_ctx.as_ref();

            if let (Some(current), Some(declared)) = (
                value.guest_language.value(),
                properties.guest_language.value(),
            ) && current != declared
            {
                let current_declared_by = value
                    .guest_language
                    .trace()
                    .iter()
                    .rev()
                    .find_map(|elem| match elem {
                        OptionalPropertyTraceElem::Override { id, .. } => Some(id.to_string()),
                        OptionalPropertyTraceElem::Skip { .. } => None,
                    })
                    .unwrap_or_default();
                return Err(format!(
                    "Conflicting guest languages: {} declares {}, but {} already declares {}",
                    id.to_string().log_color_highlight(),
                    declared.id().log_color_highlight(),
                    current_declared_by.log_color_highlight(),
                    current.id().log_color_highlight(),
                ));
            }
            value
                .guest_language
                .apply_layer(id, selection, *properties.guest_language.value());

            value.component_wasm.apply_layer(
                id,
                selection,
                properties
                    .component_wasm
                    .value()
                    .render_or_clone(template_env, template_ctx)
                    .map_err(|err| format!("Failed to render componentWasm: {}", err))?,
            );

            value.dependency_agents.apply_layer(
                id,
                selection,
                (
                    VecMergeMode::Append,
                    properties
                        .dependency_agents
                        .value()
                        .render_or_clone(template_env, template_ctx)
                        .map_err(|err| format!("Failed to render dependencies: {}", err))?,
                ),
            );

            value.dependency_tools.apply_layer(
                id,
                selection,
                (
                    VecMergeMode::Append,
                    properties
                        .dependency_tools
                        .value()
                        .render_or_clone(template_env, template_ctx)
                        .map_err(|err| format!("Failed to render dependencies: {}", err))?,
                ),
            );

            value.build.apply_layer(
                id,
                selection,
                (
                    properties.build_merge_mode.unwrap_or_default(),
                    properties
                        .build
                        .value()
                        .render_or_clone(template_env, template_ctx)
                        .map_err(|err| format!("Failed to render build: {}", err))?,
                ),
            );

            value.custom_commands.apply_layer(
                id,
                selection,
                (
                    MapMergeMode::Upsert,
                    properties
                        .custom_commands
                        .value()
                        .render_or_clone(template_env, template_ctx)
                        .map_err(|err| format!("Failed to render customCommands: {}", err))?,
                ),
            );

            value.clean.apply_layer(
                id,
                selection,
                (
                    VecMergeMode::Append,
                    properties
                        .clean
                        .value()
                        .render_or_clone(template_env, template_ctx)
                        .map_err(|err| format!("Failed to render clean: {}", err))?,
                ),
            );

            let owner_path = [
                if id.is_template() {
                    "componentTemplates"
                } else {
                    "components"
                }
                .into(),
                id.name().to_owned(),
            ];
            value.node_http_routers.apply_layer(
                id,
                selection,
                properties.node_http_routers.value().clone(),
            );
            if let Some(config) = properties.config.value() {
                config_layers.push(ConfigLayer {
                    origin: manifest_property_origin(
                        &self.source,
                        &owner_path,
                        preset.as_deref(),
                        CONFIG_FIELD,
                        id,
                    ),
                    value: config.clone(),
                    project_to_owner: true,
                });
            }
            if properties.node_http_routers.value().is_some() {
                *node_http_routers_origin = Some((self.source.clone(), id.clone(), preset));
            }

            value
                .config
                .apply_layer(id, selection, properties.config.value().clone());

            value
                .initial_card
                .apply_layer(id, selection, properties.initial_card.value().clone());

            value.env.apply_layer(
                id,
                selection,
                (
                    properties.env_merge_mode.unwrap_or_default(),
                    properties.env.value().clone(),
                ),
            );

            value.plugins.apply_layer(
                id,
                selection,
                (
                    properties.plugins_merge_mode.unwrap_or_default(),
                    properties.plugins.value().clone(),
                ),
            );

            value.files.apply_layer(
                id,
                selection,
                (
                    properties.files_merge_mode.unwrap_or_default(),
                    properties.files.value().clone(),
                ),
            );
            if let Some(layer) = &input.tool_bindings_layer {
                value
                    .tool_bindings
                    .apply_layer(id, selection, layer.clone());
            }
            file_sources.apply_layer(
                id,
                selection,
                (
                    properties.files_merge_mode.unwrap_or_default(),
                    vec![self.source.clone(); properties.files.value().len()],
                ),
            );
        }

        Ok(())
    }
}

#[derive(Clone, Debug)]
struct ResolvedAgent {
    component_name: ComponentName,
    source: PathBuf,
    properties: AgentProperties,
    layer_properties: ResolvedAgentLayers,
}

#[derive(Clone, Debug)]
pub struct Agent<'a> {
    agent_type_name: &'a AgentTypeName,
    resolved: &'a ResolvedAgent,
}

impl<'a> Agent<'a> {
    pub fn name(&self) -> &AgentTypeName {
        self.agent_type_name
    }

    pub fn component_name(&self) -> &ComponentName {
        &self.resolved.component_name
    }

    pub fn source(&self) -> &Path {
        &self.resolved.source
    }

    pub fn properties(&self) -> &AgentProperties {
        &self.resolved.properties
    }

    pub fn layer_properties(&self) -> &AgentLayerProperties {
        &self.resolved.layer_properties.properties
    }

    pub fn applied_layers(&self) -> &[(AgentLayerId, Option<String>)] {
        self.layer_properties().applied_layers.as_slice()
    }

    pub fn config(&self) -> Option<&JsonValue> {
        self.resolved.properties.config.as_ref()
    }

    pub fn config_layers(&self) -> &[ConfigLayer] {
        &self.resolved.layer_properties.config_layers
    }

    pub fn config_source_at(&self, path: &[String]) -> Option<&Path> {
        fn overlay<'a>(
            sources: &mut BTreeMap<Vec<String>, &'a Path>,
            value: &JsonValue,
            path: &mut Vec<String>,
            source: &'a Path,
        ) {
            if let JsonValue::Object(fields) = value {
                sources.remove(path.as_slice());
                for (key, child) in fields {
                    path.push(key.clone());
                    overlay(sources, child, path, source);
                    path.pop();
                }
            } else {
                sources.retain(|key, _| !key.starts_with(path));
                sources.insert(path.clone(), source);
            }
        }

        let mut sources = BTreeMap::new();
        for layer in self.config_layers() {
            overlay(
                &mut sources,
                &layer.value,
                &mut Vec::new(),
                &layer.origin.file,
            );
        }
        (0..=path.len())
            .rev()
            .find_map(|len| sources.get(&path[..len]).copied())
    }

    pub fn initial_card(&self) -> Option<&app_raw::ManifestInitialCard> {
        self.resolved.properties.initial_card.as_ref()
    }

    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.resolved.properties.env
    }

    pub fn plugins(&self) -> &[app_raw::PluginInstallation] {
        &self.resolved.properties.plugins
    }

    pub fn files(&self) -> &[ProvisionFile] {
        &self.resolved.properties.files
    }

    pub fn tool_bindings(&self) -> &BTreeMap<String, ToolBindingState> {
        &self.resolved.properties.tool_bindings
    }
}

#[derive(Clone, Debug)]
pub struct Agents {
    resolved_by_type: BTreeMap<AgentTypeName, ResolvedAgent>,
}

impl Agents {
    pub fn agent<'a>(&'a self, agent_type_name: &'a AgentTypeName) -> Option<Agent<'a>> {
        self.resolved_by_type
            .get(agent_type_name)
            .map(|resolved| Agent {
                agent_type_name,
                resolved,
            })
    }
}

#[derive(Clone, Debug)]
pub struct Component<'a> {
    component_name: &'a ComponentName,
    temp_dir: &'a Path,
    properties: &'a WithSource<(ComponentProperties, ResolvedComponentLayers)>,
}

impl<'a> Component<'a> {
    pub fn name(&self) -> &ComponentName {
        self.component_name
    }

    // The guest language declared by the applied component templates.
    pub fn guest_language(&self) -> Option<GuestLanguage> {
        *self.layer_properties().guest_language.value()
    }

    pub fn source(&self) -> &Path {
        &self.properties.source
    }

    pub fn initial_card(&self) -> Option<&app_raw::ManifestInitialCard> {
        self.layer_properties().initial_card.value().as_ref()
    }

    pub fn applied_layers(&self) -> &[(ComponentLayerId, Option<String>)] {
        self.layer_properties().applied_layers.as_slice()
    }

    pub fn fast_presets(&self) -> &BTreeSet<String> {
        &self.layer_properties().fast_presets
    }

    // The manifest component dir property
    pub fn dir(&self) -> Option<&Path> {
        self.properties().dir.as_deref()
    }

    // Fully resolved component dir
    pub fn component_dir(&self) -> &Path {
        &self.properties.value.0.component_dir
    }

    pub fn properties(&self) -> &ComponentProperties {
        &self.properties.value.0
    }

    pub fn layer_properties(&self) -> &ComponentLayerProperties {
        &self.resolved_layers().properties
    }

    pub fn config_layers(&self) -> &[ConfigLayer] {
        &self.resolved_layers().config_layers
    }

    fn resolved_layers(&self) -> &ResolvedComponentLayers {
        &self.properties.value.1
    }

    pub fn name_as_safe_path_elem(&self) -> String {
        self.component_name.as_str().replace(":", "_")
    }

    pub fn generated_base_wit(&self) -> PathBuf {
        self.temp_dir
            .join("generated-base-wit")
            .join(self.name_as_safe_path_elem())
    }

    pub fn generated_base_wit_exports_package_dir(
        &self,
        exports_package_name: &wit_parser::PackageName,
    ) -> PathBuf {
        self.generated_base_wit()
            .join("deps")
            .join(format!(
                "{}_{}",
                exports_package_name.namespace, exports_package_name.name
            ))
            .join("exports.wit")
    }

    pub fn wasm(&self) -> PathBuf {
        self.component_dir()
            .join(self.properties().component_wasm.clone())
    }

    /// File for storing extracted component metadata (agent types and tools)
    pub fn extracted_component_metadata(&self, source_wasm_path: &Path) -> PathBuf {
        extracted_component_metadata_path(
            self.temp_dir,
            self.component_name,
            source_wasm_path,
            crate::version(),
        )
    }

    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.properties().env
    }

    pub fn config(&self) -> &Option<JsonValue> {
        &self.properties().config
    }

    pub fn files(&self) -> &Vec<InitialComponentFile> {
        &self.properties().files
    }

    pub fn plugins(&self) -> &Vec<PluginInstallation> {
        &self.properties().plugins
    }

    pub fn custom_commands(&self) -> &BTreeMap<String, Vec<app_raw::ExternalCommand>> {
        &self.properties().custom_commands
    }

    pub fn build_commands(&self) -> &Vec<app_raw::BuildCommand> {
        &self.properties().build
    }

    pub fn clean(&self) -> &Vec<String> {
        &self.properties().clean
    }

    pub fn agent_base_properties(&self) -> app_raw::AgentLayerProperties {
        app_raw::AgentLayerProperties {
            config: self.layer_properties().config.value().clone(),
            initial_card: self.layer_properties().initial_card.value().clone(),
            env_merge_mode: None,
            env: Some(self.layer_properties().env.value().clone()),
            plugins_merge_mode: None,
            plugins: Some(self.layer_properties().plugins.value().clone()),
            files_merge_mode: None,
            files: None,
            tools: None,
        }
    }

    fn tool_base_layer(&self) -> ToolLayerInput {
        ToolLayerInput::from_component_properties(self.resolved_layers())
    }
}

pub fn extracted_component_metadata_path(
    temp_dir: &Path,
    component_name: &ComponentName,
    source_wasm_path: &Path,
    cli_version: &str,
) -> PathBuf {
    let cache_key = serde_json::to_string(&(source_wasm_path.display().to_string(), cli_version))
        .expect("metadata cache key must be serializable");
    temp_dir.join("extracted-component-metadata").join(format!(
        "{}-{}.json",
        component_name.as_str(),
        blake3::hash(cache_key.as_bytes()).to_hex()
    ))
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentLayerProperties {
    #[serde(
        serialize_with = "ComponentLayerProperties::serialize_applied_layers",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub applied_layers: Vec<(ComponentLayerId, Option<String>)>,

    #[serde(skip)]
    fast_presets: BTreeSet<String>,
    pub guest_language: OptionalProperty<ComponentLayer, GuestLanguage>,
    pub component_wasm: OptionalProperty<ComponentLayer, String>,
    pub dependency_agents: VecProperty<ComponentLayer, app_raw::ComponentDependencyReference>,
    pub dependency_tools: VecProperty<ComponentLayer, app_raw::ComponentDependencyReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_merge_mode: Option<VecMergeMode>,
    pub build: VecProperty<ComponentLayer, app_raw::BuildCommand>,
    pub custom_commands: MapProperty<ComponentLayer, String, Vec<app_raw::ExternalCommand>>,
    pub clean: VecProperty<ComponentLayer, String>,
    pub node_http_routers:
        OptionalProperty<ComponentLayer, IndexMap<String, app_raw::NodeHttpRouter>>,
    pub config: JsonProperty<ComponentLayer>,
    pub initial_card: OptionalProperty<ComponentLayer, app_raw::ManifestInitialCard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_merge_mode: Option<MapMergeMode>,
    pub env: MapProperty<ComponentLayer, String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugins_merge_mode: Option<VecMergeMode>,
    pub plugins: VecProperty<ComponentLayer, app_raw::PluginInstallation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_merge_mode: Option<VecMergeMode>,
    pub files: VecProperty<ComponentLayer, app_raw::InitialComponentFile>,
    pub tool_bindings: ToolBindingsProperty<ComponentLayer>,
}

#[derive(Clone, Debug, Serialize)]
struct ComponentLayerInput {
    properties: ComponentLayerProperties,
    tool_bindings_layer: Option<Vec<String>>,
    fast: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedComponentLayers {
    pub properties: ComponentLayerProperties,
    pub config_layers: Vec<ConfigLayer>,
    node_http_routers_origin: Option<(PathBuf, ComponentLayerId, Option<String>)>,
    file_sources: VecProperty<ComponentLayer, PathBuf>,
}

impl From<app_raw::ComponentLayerProperties> for ComponentLayerInput {
    fn from(value: app_raw::ComponentLayerProperties) -> Self {
        let tool_bindings_layer = value.agent_properties.tools;
        let properties = ComponentLayerProperties {
            applied_layers: vec![],
            fast_presets: BTreeSet::new(),
            guest_language: value.guest_language.into(),
            component_wasm: value.component_wasm.into(),
            dependency_agents: value.dependencies.agents.into(),
            dependency_tools: value.dependencies.tools.into(),
            build_merge_mode: value.build_merge_mode,
            build: value.build.into(),
            custom_commands: value.custom_commands.into(),
            clean: value.clean.into(),
            node_http_routers: value.node_http_routers.into(),
            config: value.agent_properties.config.into(),
            initial_card: value.agent_properties.initial_card.into(),
            env_merge_mode: value.agent_properties.env_merge_mode,
            env: value.agent_properties.env.unwrap_or_default().into(),
            plugins_merge_mode: value.agent_properties.plugins_merge_mode,
            plugins: value.agent_properties.plugins.unwrap_or_default().into(),
            files_merge_mode: value.agent_properties.files_merge_mode,
            files: value.agent_properties.files.unwrap_or_default().into(),
            tool_bindings: ToolBindingsProperty::default(),
        };
        Self {
            properties,
            tool_bindings_layer,
            fast: false,
        }
    }
}

impl ResolvedComponentLayers {
    fn validated_node_http_routers(
        &self,
        validation: &mut ValidationBuilder,
    ) -> Option<IndexMap<String, NodeHttpRouter>> {
        let routers = self.properties.node_http_routers.value().as_ref()?;
        let (source, layer, preset) = self
            .node_http_routers_origin
            .as_ref()
            .expect("resolved router table has a defining layer");
        let mut context = vec![
            ("router source", source.display().to_string()),
            ("layer", layer.to_string()),
        ];
        if let Some(preset) = preset {
            context.push(("preset", preset.clone()));
        }
        Some(validation.with_context_returning(context, |validation| {
            let mut names = BTreeMap::new();
            routers
                .iter()
                .filter_map(|(port, raw)| {
                    validation.with_context_returning(
                        vec![("nodeHttpRouters port", port.clone())],
                        |validation| match NodeHttpRouter::from_raw(raw) {
                            Ok(router) => {
                                if let Some(first_port) = names.get(&router.name) {
                                    validation.add_error(format!(
                                        "nodeHttpRouters.name '{}' is also used at port {first_port}; router names must be unique within the effective table",
                                        router.name
                                    ));
                                    None
                                } else {
                                    names.insert(router.name.clone(), port.clone());
                                    Some((port.clone(), router))
                                }
                            }
                            Err((field, error)) => {
                                validation.add_error(format!("nodeHttpRouters.{field}: {error}"));
                                None
                            }
                        },
                    ).0
                })
                .collect()
        }).0)
    }
}

impl ComponentLayerProperties {
    pub fn compact_traces(&mut self) {
        self.guest_language.compact_trace();
        self.component_wasm.compact_trace();
        self.dependency_agents.compact_trace();
        self.dependency_tools.compact_trace();
        self.build.compact_trace();
        self.custom_commands.compact_trace();
        self.clean.compact_trace();
        self.node_http_routers.compact_trace();
        self.config.compact_trace();
        self.initial_card.compact_trace();
        self.env.compact_trace();
        self.plugins.compact_trace();
        self.files.compact_trace();
        self.tool_bindings.compact_trace();
    }

    pub fn with_compacted_traces(&self) -> Self {
        let mut props = self.clone();
        props.compact_traces();
        props
    }

    pub fn serialize_applied_layers<S>(
        applied_layers: &[(ComponentLayerId, Option<String>)],
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        applied_layers
            .iter()
            .map(|(id, selection)| match selection {
                Some(selection) => {
                    format!("{}[{}]", id.name(), selection.as_str())
                }
                None => id.name().to_string(),
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolLayerId {
    Component(ComponentName),
    ToolTemplate(ToolName, String),
    ToolCommon(ToolName),
    ToolEnvironmentPresets(ToolName),
    ToolCustomPresets(ToolName),
}

impl Display for ToolLayerId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Component(component_name) => write!(f, "component:{component_name}"),
            Self::ToolTemplate(tool_name, template_name) => {
                write!(f, "tool:{tool_name}:template:{template_name}")
            }
            Self::ToolCommon(tool_name) => write!(f, "tool:{tool_name}:common"),
            Self::ToolEnvironmentPresets(tool_name) => {
                write!(f, "tool:{tool_name}:environment-presets")
            }
            Self::ToolCustomPresets(tool_name) => {
                write!(f, "tool:{tool_name}:custom-presets")
            }
        }
    }
}

impl ToolLayerId {
    fn is_environment_preset(&self) -> bool {
        matches!(self, Self::ToolEnvironmentPresets(_))
    }
}

#[derive(Debug, Clone, Serialize)]
struct ToolLayer {
    id: ToolLayerId,
    parents: Vec<ToolLayerId>,
    properties: ToolLayerPropertiesKind,
}

#[derive(Debug, Clone, Serialize)]
enum ToolLayerPropertiesKind {
    Empty,
    Common(Box<ToolLayerInput>),
    Presets {
        presets: IndexMap<String, ToolLayerInput>,
        default_preset: String,
    },
}

#[derive(Debug, Clone, Serialize)]
struct ToolLayerInput {
    properties: app_raw::ToolLayerProperties,
    files: Vec<ProvisionFile>,
    config_layers: Vec<ConfigLayer>,
}

impl ToolLayerInput {
    fn from_raw(
        mut properties: app_raw::ToolLayerProperties,
        source: &Path,
        path: &[String],
    ) -> Self {
        let files = properties
            .files
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|file| ProvisionFile {
                source: source.to_path_buf(),
                file,
            })
            .collect();
        let config_layers = properties
            .config
            .iter()
            .map(|value| ConfigLayer {
                origin: manifest_property_origin(source, path, None, CONFIG_FIELD, &""),
                value: value.clone(),
                project_to_owner: false,
            })
            .collect();
        Self {
            properties,
            files,
            config_layers,
        }
    }

    fn from_raw_presets(
        presets: IndexMap<String, app_raw::ToolLayerProperties>,
        source: &Path,
        path: &[String],
        preset_prefix: &str,
    ) -> IndexMap<String, Self> {
        presets
            .into_iter()
            .map(|(name, properties)| {
                let mut path = path.to_vec();
                path.extend([PRESETS_FIELD.into(), format!("{preset_prefix}{name}")]);
                let input = Self::from_raw(properties, source, &path);
                (name, input)
            })
            .collect()
    }

    fn from_component_properties(resolved: &ResolvedComponentLayers) -> Self {
        let properties = &resolved.properties;
        Self {
            config_layers: resolved.config_layers.clone(),
            properties: app_raw::ToolLayerProperties {
                binding: Default::default(),
                initial_card: properties.initial_card.value().clone(),
                config: properties.config.value().clone(),
                env_merge_mode: None,
                env: Some(properties.env.value().clone()),
                plugins_merge_mode: None,
                plugins: Some(properties.plugins.value().clone()),
                files_merge_mode: None,
                files: None,
            },
            files: resolved.provision_files(),
        }
    }
}

impl ResolvedComponentLayers {
    fn provision_files(&self) -> Vec<ProvisionFile> {
        debug_assert_eq!(
            self.properties.files.value().len(),
            self.file_sources.value().len()
        );
        self.properties
            .files
            .value()
            .iter()
            .cloned()
            .zip(self.file_sources.value().iter().cloned())
            .map(|(file, source)| ProvisionFile { source, file })
            .collect()
    }
}

impl Layer for ToolLayer {
    type Id = ToolLayerId;
    type Value = ResolvedToolLayers;
    type Selector = ComponentPresetSelector;
    type AppliedSelection = String;
    type ApplyContext = ();
    type ApplyError = String;

    fn id(&self) -> &Self::Id {
        &self.id
    }

    fn parent_layers(&self) -> &[Self::Id] {
        &self.parents
    }

    fn apply_onto_parent(
        &self,
        _ctx: &Self::ApplyContext,
        selector: &Self::Selector,
        value: &mut Self::Value,
    ) -> Result<(), Self::ApplyError> {
        let ResolvedToolLayers {
            properties: value,
            config_layers,
        } = value;
        let (property_layers_to_apply, selection) = match &self.properties {
            ToolLayerPropertiesKind::Empty => (Vec::new(), None),
            ToolLayerPropertiesKind::Common(properties) => (vec![properties.as_ref()], None),
            ToolLayerPropertiesKind::Presets {
                presets,
                default_preset,
            } => {
                if self.id.is_environment_preset() {
                    (
                        presets
                            .get(&selector.environment.0)
                            .into_iter()
                            .collect::<Vec<_>>(),
                        Some(format!("{APP_ENV_PRESET_PREFIX}{}", selector.environment.0)),
                    )
                } else {
                    let selected = selector.matching_presets(presets);
                    if selected.is_empty() {
                        (
                            presets.get(default_preset).into_iter().collect(),
                            Some(default_preset.clone()),
                        )
                    } else {
                        (
                            selected.iter().map(|(preset, _)| *preset).collect(),
                            Some(selected.iter().map(|(_, name)| *name).join(", ")),
                        )
                    }
                }
            }
        };

        let selection = selection.as_ref();
        let id = self.id();
        if !property_layers_to_apply.is_empty() {
            value.applied_layers.push((id.clone(), selection.cloned()));
        }

        for layer in property_layers_to_apply {
            let properties = &layer.properties;
            value.binding.apply(properties.binding.clone());
            value
                .initial_card
                .apply_layer(id, selection, properties.initial_card.clone());
            for config in &layer.config_layers {
                let mut config = config.clone();
                if config.origin.layer.is_empty() {
                    config.origin.layer = id.to_string();
                }
                config_layers.push(config);
            }
            value
                .config
                .apply_layer(id, selection, properties.config.clone());
            value.env.apply_layer(
                id,
                selection,
                (
                    properties.env_merge_mode.unwrap_or_default(),
                    properties.env.clone().unwrap_or_default(),
                ),
            );
            value.plugins.apply_layer(
                id,
                selection,
                (
                    properties.plugins_merge_mode.unwrap_or_default(),
                    properties.plugins.clone().unwrap_or_default(),
                ),
            );
            value.files.apply_layer(
                id,
                selection,
                (
                    properties.files_merge_mode.unwrap_or_default(),
                    layer.files.clone(),
                ),
            );
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ToolLayerProperties {
    #[serde(
        serialize_with = "ToolLayerProperties::serialize_applied_layers",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub applied_layers: Vec<(ToolLayerId, Option<String>)>,
    pub binding: ToolBindingState,
    initial_card: OptionalProperty<ToolLayer, app_raw::ManifestInitialCard>,
    config: JsonProperty<ToolLayer>,
    env: MapProperty<ToolLayer, String, String>,
    plugins: VecProperty<ToolLayer, app_raw::PluginInstallation>,
    files: VecProperty<ToolLayer, ProvisionFile>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedToolLayers {
    pub properties: ToolLayerProperties,
    pub config_layers: Vec<ConfigLayer>,
}

impl ToolLayerProperties {
    pub fn compact_traces(&mut self) {
        self.initial_card.compact_trace();
        self.config.compact_trace();
        self.env.compact_trace();
        self.plugins.compact_trace();
        self.files.compact_trace();
    }

    pub fn with_compacted_traces(&self) -> Self {
        let mut properties = self.clone();
        properties.compact_traces();
        properties
    }

    fn serialize_applied_layers<S>(
        applied_layers: &[(ToolLayerId, Option<String>)],
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        applied_layers
            .iter()
            .map(|(id, selection)| match selection {
                Some(selection) => format!("{id}[{selection}]"),
                None => id.to_string(),
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}

#[derive(Clone, Debug)]
pub struct ToolProvisionProperties {
    pub binding: ToolBindingState,
    pub initial_card: Option<app_raw::ManifestInitialCard>,
    pub config: Option<JsonValue>,
    pub env: BTreeMap<String, String>,
    pub plugins: Vec<app_raw::PluginInstallation>,
    pub files: Vec<ProvisionFile>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionFile {
    pub source: PathBuf,
    pub file: app_raw::InitialComponentFile,
}

impl ToolProvisionProperties {
    fn from_resolved(properties: &ToolLayerProperties) -> Self {
        Self {
            binding: properties.binding.clone(),
            initial_card: properties.initial_card.value().clone(),
            config: properties.config.value().clone(),
            env: properties
                .env
                .value()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            plugins: properties.plugins.value().clone(),
            files: properties.files.value().clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedToolProvision {
    pub source: PathBuf,
    pub properties: ToolProvisionProperties,
    pub layer_properties: ResolvedToolLayers,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentLayerId {
    Component(ComponentName),
    AgentPackage(AgentTypeName),
    AgentTemplate(AgentTypeName, String),
    AgentCommon(AgentTypeName),
    AgentEnvironmentPresets(AgentTypeName),
    AgentCustomPresets(AgentTypeName),
}

impl Display for AgentLayerId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentLayerId::Component(component_name) => {
                write!(f, "component:{component_name}")
            }
            AgentLayerId::AgentPackage(agent_type_name) => {
                write!(f, "agent:{}:package", agent_type_name.0)
            }
            AgentLayerId::AgentTemplate(agent_type_name, template_name) => {
                write!(f, "agent:{}:template:{}", agent_type_name.0, template_name)
            }
            AgentLayerId::AgentEnvironmentPresets(agent_type_name) => {
                write!(f, "agent:{}:environment-presets", agent_type_name.0)
            }
            AgentLayerId::AgentCustomPresets(agent_type_name) => {
                write!(f, "agent:{}:custom-presets", agent_type_name.0)
            }
            AgentLayerId::AgentCommon(agent_type_name) => {
                write!(f, "agent:{}:common", agent_type_name.0)
            }
        }
    }
}

impl AgentLayerId {
    pub fn name(&self) -> String {
        self.to_string()
    }

    pub fn is_environment_preset(&self) -> bool {
        matches!(self, AgentLayerId::AgentEnvironmentPresets(_))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentLayer {
    id: AgentLayerId,
    parents: Vec<AgentLayerId>,
    source: PathBuf,
    properties: AgentLayerPropertiesKind,
}

#[derive(Debug, Clone, Serialize)]
enum AgentLayerPropertiesKind {
    Empty,
    ComponentBase {
        properties: Box<app_raw::AgentLayerProperties>,
        tool_bindings: ToolBindingsProperty<AgentLayer>,
        config_layers: Vec<ConfigLayer>,
        config: JsonProperty<ComponentLayer>,
        files: Vec<ProvisionFile>,
    },
    ComponentTemplate {
        properties: Box<app_raw::AgentLayerProperties>,
        tool_bindings: ToolBindingsProperty<ComponentLayer>,
        config_layers: Vec<ConfigLayer>,
        config: JsonProperty<ComponentLayer>,
        files: Vec<ProvisionFile>,
    },
    Common(Box<app_raw::AgentLayerProperties>),
    Package {
        properties: Box<app_raw::AgentLayerProperties>,
        origin: golem_common::model::component_metadata::ConfigPackageOrigin,
    },
    Presets {
        presets: IndexMap<String, app_raw::AgentLayerProperties>,
        default_preset: String,
    },
}

impl Layer for AgentLayer {
    type Id = AgentLayerId;
    type Value = ResolvedAgentLayers;
    type Selector = ComponentPresetSelector;
    type AppliedSelection = String;
    type ApplyContext = ();
    type ApplyError = String;

    fn id(&self) -> &Self::Id {
        &self.id
    }

    fn parent_layers(&self) -> &[Self::Id] {
        &self.parents
    }

    fn apply_onto_parent(
        &self,
        _ctx: &Self::ApplyContext,
        selector: &Self::Selector,
        value: &mut Self::Value,
    ) -> Result<(), Self::ApplyError> {
        let ResolvedAgentLayers {
            properties: value,
            config_layers: resolved_config_layers,
        } = value;
        let (property_layers_to_apply, selection) = match &self.properties {
            AgentLayerPropertiesKind::ComponentBase {
                properties,
                tool_bindings,
                config_layers,
                ..
            } => {
                value.tool_bindings = tool_bindings.clone();
                resolved_config_layers.extend(config_layers.clone());
                (vec![(properties.as_ref(), None)], None)
            }
            AgentLayerPropertiesKind::ComponentTemplate {
                properties,
                tool_bindings,
                config_layers,
                ..
            } => {
                value.tool_bindings.apply_template(&self.id, tool_bindings);
                resolved_config_layers.extend(config_layers.clone());
                (vec![(properties.as_ref(), None)], None)
            }
            AgentLayerPropertiesKind::Empty => (vec![], None),
            AgentLayerPropertiesKind::Common(properties)
            | AgentLayerPropertiesKind::Package { properties, .. } => {
                (vec![(properties.as_ref(), None)], None)
            }
            AgentLayerPropertiesKind::Presets {
                presets,
                default_preset,
            } => {
                if self.id.is_environment_preset() {
                    (
                        presets
                            .get(&selector.environment.0)
                            .into_iter()
                            .map(|properties| {
                                (
                                    properties,
                                    Some(format!(
                                        "{APP_ENV_PRESET_PREFIX}{}",
                                        selector.environment.0
                                    )),
                                )
                            })
                            .collect::<Vec<_>>(),
                        Some(format!("{APP_ENV_PRESET_PREFIX}{}", selector.environment.0)),
                    )
                } else {
                    let selected = selector.matching_presets(presets);

                    if selected.is_empty() {
                        (
                            presets
                                .get(default_preset)
                                .map(|properties| (properties, Some(default_preset.clone())))
                                .into_iter()
                                .collect::<Vec<_>>(),
                            Some(default_preset.to_string()),
                        )
                    } else {
                        (
                            selected
                                .iter()
                                .map(|(preset, name)| (*preset, Some((*name).to_owned())))
                                .collect::<Vec<_>>(),
                            Some(selected.iter().map(|(_, name)| *name).join(", ")),
                        )
                    }
                }
            }
        };

        let selection = selection.as_ref();
        let id = self.id();
        if !property_layers_to_apply.is_empty() {
            value.applied_layers.push((id.clone(), selection.cloned()));
        }

        for (properties, preset) in property_layers_to_apply {
            if let AgentLayerId::AgentPackage(name)
            | AgentLayerId::AgentCommon(name)
            | AgentLayerId::AgentEnvironmentPresets(name)
            | AgentLayerId::AgentCustomPresets(name) = id
                && let Some(config) = &properties.config
            {
                let mut origin = manifest_property_origin(
                    &self.source,
                    &["agents".into(), name.0.clone()],
                    preset.as_deref(),
                    CONFIG_FIELD,
                    id,
                );
                if let AgentLayerPropertiesKind::Package {
                    origin: package, ..
                } = &self.properties
                {
                    origin.package = Some(package.clone());
                }
                resolved_config_layers.push(ConfigLayer {
                    origin,
                    value: config.clone(),
                    project_to_owner: false,
                });
            }
            match &self.properties {
                AgentLayerPropertiesKind::ComponentBase { config, .. }
                | AgentLayerPropertiesKind::ComponentTemplate { config, .. } => {
                    value
                        .config
                        .apply_layer(id, selection, config.value().clone());
                }
                _ => value
                    .config
                    .apply_layer(id, selection, properties.config.clone()),
            }
            value
                .initial_card
                .apply_layer(id, selection, properties.initial_card.clone());
            value.env.apply_layer(
                id,
                selection,
                (
                    properties.env_merge_mode.unwrap_or_default(),
                    properties.env.clone().unwrap_or_default(),
                ),
            );
            value.plugins.apply_layer(
                id,
                selection,
                (
                    properties.plugins_merge_mode.unwrap_or_default(),
                    properties.plugins.clone().unwrap_or_default(),
                ),
            );
            value.files.apply_layer(
                id,
                selection,
                (
                    properties.files_merge_mode.unwrap_or_default(),
                    match &self.properties {
                        AgentLayerPropertiesKind::ComponentBase { files, .. }
                        | AgentLayerPropertiesKind::ComponentTemplate { files, .. } => {
                            files.clone()
                        }
                        _ => properties
                            .files
                            .iter()
                            .flatten()
                            .cloned()
                            .map(|file| ProvisionFile {
                                source: self.source.clone(),
                                file,
                            })
                            .collect(),
                    },
                ),
            );
            if let Some(names) = &properties.tools {
                value
                    .tool_bindings
                    .apply_layer(id, selection, names.clone());
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLayerProperties {
    #[serde(
        serialize_with = "AgentLayerProperties::serialize_applied_layers",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub applied_layers: Vec<(AgentLayerId, Option<String>)>,
    pub config: JsonProperty<AgentLayer>,
    pub initial_card: OptionalProperty<AgentLayer, app_raw::ManifestInitialCard>,
    pub env: MapProperty<AgentLayer, String, String>,
    pub plugins: VecProperty<AgentLayer, app_raw::PluginInstallation>,
    pub files: VecProperty<AgentLayer, ProvisionFile>,
    pub tool_bindings: ToolBindingsProperty<AgentLayer>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedAgentLayers {
    pub properties: AgentLayerProperties,
    config_layers: Vec<ConfigLayer>,
}

impl ResolvedAgentLayers {
    fn from_store(
        id: &AgentLayerId,
        selector: &ComponentPresetSelector,
        store: &Store<AgentLayer>,
    ) -> Result<Self, String> {
        store
            .value(id, selector, &())
            .map_err(|err| err.to_string())
    }
}

impl AgentLayerProperties {
    pub fn compact_traces(&mut self) {
        self.config.compact_trace();
        self.initial_card.compact_trace();
        self.env.compact_trace();
        self.plugins.compact_trace();
        self.files.compact_trace();
        self.tool_bindings.compact_trace();
    }

    pub fn with_compacted_traces(&self) -> Self {
        let mut props = self.clone();
        props.compact_traces();
        props
    }

    pub fn serialize_applied_layers<S>(
        applied_layers: &[(AgentLayerId, Option<String>)],
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        applied_layers
            .iter()
            .map(|(id, selection)| match selection {
                Some(selection) => {
                    format!("{}[{}]", id.name(), selection.as_str())
                }
                None => id.name().to_string(),
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}

#[derive(Clone, Debug)]
pub struct AgentProperties {
    pub config: Option<JsonValue>,
    pub initial_card: Option<app_raw::ManifestInitialCard>,
    pub env: BTreeMap<String, String>,
    pub plugins: Vec<app_raw::PluginInstallation>,
    pub files: Vec<ProvisionFile>,
    pub tool_bindings: BTreeMap<String, ToolBindingState>,
}

impl AgentProperties {
    fn from_resolved(layer_properties: &AgentLayerProperties) -> Self {
        Self {
            config: layer_properties.config.value().clone(),
            initial_card: layer_properties.initial_card.value().clone(),
            env: layer_properties
                .env
                .value()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            plugins: layer_properties.plugins.value().clone(),
            files: layer_properties.files.value().clone(),
            tool_bindings: layer_properties
                .tool_bindings
                .value()
                .iter()
                .map(|(name, binding)| (name.clone(), binding.clone()))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHttpRouter {
    name: String,
    mount: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cors: Option<Vec<String>>,
}

impl NodeHttpRouter {
    fn from_raw(raw: &app_raw::NodeHttpRouter) -> Result<Self, (&'static str, String)> {
        if !raw.name.split(['_', '-']).all(|segment| {
            segment
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
                && segment.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }) {
            return Err(("name", "must contain ASCII alphanumeric segments starting with a letter, separated by a single '_' or '-'".into()));
        }
        if raw.mount.contains(['*', '$', '?', '#']) {
            return Err((
                "mount",
                "must be a literal absolute URI path without raw '*', '$', '?', or '#'".into(),
            ));
        }
        let target = golem_schema::http::HttpRequestTarget::parse(&raw.mount).map_err(|error| {
            (
                "mount",
                format!("must be a safe absolute URI path ({error})"),
            )
        })?;
        if target.trailing_slash() {
            return Err((
                "mount",
                "must not have a trailing slash except for '/'".into(),
            ));
        }
        Ok(Self {
            name: raw.name.clone(),
            mount: raw.mount.clone(),
            auth: raw.auth,
            cors: raw.cors.clone(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct ComponentProperties {
    pub dir: Option<PathBuf>, // Relative path starting from the defining golem.yaml
    pub component_dir: PathBuf, // Resolved canonical component path
    pub component_wasm: String,
    pub dependencies: Vec<ComponentDependency>,
    pub build: Vec<app_raw::BuildCommand>,
    pub custom_commands: BTreeMap<String, Vec<app_raw::ExternalCommand>>,
    pub clean: Vec<String>,
    pub files: Vec<InitialComponentFile>,
    pub plugins: Vec<PluginInstallation>,
    pub env: BTreeMap<String, String>,
    pub config: Option<JsonValue>,
    pub initial_card: Option<app_raw::ManifestInitialCard>,
}

impl ComponentProperties {
    fn from_merged(
        validation: &mut ValidationBuilder,
        dir: Option<PathBuf>,
        component_dir: PathBuf,
        merged: &ResolvedComponentLayers,
        node_http_routers: Option<IndexMap<String, NodeHttpRouter>>,
    ) -> Self {
        let files = merged
            .provision_files()
            .into_iter()
            .filter_map(|file| InitialComponentFile::from_raw(validation, &file.source, file.file))
            .collect();
        let merged = &merged.properties;
        let plugins = merged.plugins.value().clone();

        let routers = node_http_routers.unwrap_or_default();
        let routers =
            serde_json::to_string(&routers).expect("router configuration is serializable");
        let mut build = merged.build.value().clone();
        for command in &mut build {
            if let app_raw::BuildCommand::External(command) = command {
                // A reserved build input, not an environment variable of deployed agents.
                command
                    .env
                    .insert("GOLEM_NODE_HTTP_ROUTERS".to_string(), routers.clone());
            }
        }

        let properties = Self {
            dir,
            component_dir,
            component_wasm: merged.component_wasm.value().clone().unwrap_or_default(),
            dependencies: Self::validate_dependencies(
                validation,
                merged.dependency_agents.value(),
                merged.dependency_tools.value(),
            ),
            build,
            custom_commands: merged
                .custom_commands
                .value()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            clean: merged.clean.value().clone(),
            files,
            plugins,
            env: Self::validate_and_normalize_env(validation, merged.env.value().iter()),
            config: merged.config.value().clone(),
            initial_card: merged.initial_card.value().clone(),
        };

        if properties.component_wasm.is_empty() {
            validation.add_error(format!(
                "Property {} is empty or undefined",
                "componentWasm".log_color_highlight()
            ));
        }

        properties
    }

    fn validate_dependencies(
        validation: &mut ValidationBuilder,
        agent_dependencies: &[app_raw::ComponentDependencyReference],
        tool_dependencies: &[app_raw::ComponentDependencyReference],
    ) -> Vec<ComponentDependency> {
        let agents = agent_dependencies
            .iter()
            .filter_map(|dependency| {
                parse_local_component_dependency_reference(validation, "agent", dependency).map(
                    |(component_name, name)| ComponentDependency::Agent {
                        component_name,
                        agent_type_name: AgentTypeName(name),
                    },
                )
            })
            .collect::<Vec<_>>();
        let tools = tool_dependencies.iter().filter_map(|dependency| {
            let (source, name) = match dependency {
                app_raw::ComponentDependencyReference::Shortcut(shortcut) => {
                    if shortcut.contains('/') {
                        let (component_name, name) = parse_local_component_dependency_reference(
                            validation, "tool", dependency,
                        )?;
                        (SubjectSource::Local { component_name }, name)
                    } else {
                        (SubjectSource::RemoteRelease, shortcut.clone())
                    }
                }
                app_raw::ComponentDependencyReference::Structured(_) => {
                    let (component_name, name) =
                        parse_local_component_dependency_reference(validation, "tool", dependency)?;
                    (SubjectSource::Local { component_name }, name)
                }
            };
            match ToolName::try_from(name.as_str()) {
                Ok(tool_name) => Some(ComponentDependency::Tool { source, tool_name }),
                Err(err) => {
                    validation.add_error(format!(
                        "Invalid tool dependency name: {}. {}",
                        name.log_color_error_highlight(),
                        err
                    ));
                    None
                }
            }
        });

        agents.into_iter().chain(tools).collect()
    }

    fn validate_and_normalize_env(
        validation: &mut ValidationBuilder,
        env: impl IntoIterator<Item = (impl AsRef<str>, impl AsRef<str>)>,
    ) -> BTreeMap<String, String> {
        env.into_iter()
            .map(|(key, value)| {
                let key = key.as_ref();
                let value = value.as_ref();

                let upper_case_key = key.to_uppercase();
                if upper_case_key.as_str() != key {
                    validation.add_error(format!(
                        "Only uppercase environment variable names are allowed, found: {}",
                        key.log_color_highlight()
                    ));
                }
                if upper_case_key.starts_with("GOLEM_") {
                    validation.add_warn(format!(
                        concat!(
                        "Using environment names starting with 'GOLEM_' ({}) is not recommended, ",
                        "as those are reserved for variables set by Golem and might be overridden."
                        ),
                        key.log_color_highlight()
                    ));
                }
                (upper_case_key, value.to_string())
            })
            .collect()
    }
}

fn parse_local_component_dependency_reference(
    validation: &mut ValidationBuilder,
    kind: &str,
    dependency: &app_raw::ComponentDependencyReference,
) -> Option<(ComponentName, String)> {
    let (component, name) = match dependency {
        app_raw::ComponentDependencyReference::Shortcut(shortcut) => {
            let Some((component, name)) = shortcut.split_once('/') else {
                validation.add_error(format!(
                    "Invalid {kind} dependency {}. Expected 'component/name' or an object with 'component' and 'name' fields",
                    shortcut.log_color_error_highlight(),
                ));
                return None;
            };
            (component, name)
        }
        app_raw::ComponentDependencyReference::Structured(structured) => {
            (structured.component.as_str(), structured.name.as_str())
        }
    };
    let component_name = parse_dependency_component(validation, kind, component, name)?;
    Some((component_name, name.to_string()))
}

fn parse_dependency_component(
    validation: &mut ValidationBuilder,
    kind: &str,
    component: &str,
    name: &str,
) -> Option<ComponentName> {
    if name.is_empty() {
        validation.add_error(format!(
            "Invalid {kind} dependency for component {}. Dependency name must not be empty",
            component.log_color_error_highlight(),
        ));
        return None;
    }

    match ComponentName::try_from(component) {
        Ok(component_name) => Some(component_name),
        Err(err) => {
            validation.add_error(format!(
                "Invalid {kind} dependency component {}. {}",
                component.log_color_error_highlight(),
                err,
            ));
            None
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalFilePathWithPermissions {
    pub path: CanonicalFilePath,
    pub permissions: AgentFilePermissions,
}

impl CanonicalFilePathWithPermissions {
    pub fn extend_path(&mut self, path: &str) -> Result<(), String> {
        self.path.extend(path)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitialComponentFile {
    pub source: InitialComponentFileSource,
    pub target: CanonicalFilePathWithPermissions,
}

impl InitialComponentFile {
    pub fn from_raw(
        validation: &mut ValidationBuilder,
        source: &Path,
        file: app_raw::InitialComponentFile,
    ) -> Option<InitialComponentFile> {
        let source = InitialComponentFileSource::new(&file.source_path, source)
            .map_err(|err| {
                validation.push_context("source", file.source_path.to_string());
                validation.add_error(err);
                validation.pop_context();
            })
            .ok()?;

        Some(InitialComponentFile {
            source,
            target: CanonicalFilePathWithPermissions {
                path: file.target_path,
                permissions: file.permissions.unwrap_or(AgentFilePermissions::ReadOnly),
            },
        })
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitialComponentFileSource(Url);

impl InitialComponentFileSource {
    pub fn new(url_string: &str, relative_to: &Path) -> Result<Self, String> {
        // Try to parse the URL as an absolute URL
        let url = Url::parse(url_string).or_else(|_| {
            // If that fails, try to parse it as a relative path
            let relative_parent = relative_to.parent().expect("Failed to get parent");
            let absolute_relative_to =
                fs::absolute_lexical_path(relative_parent).map_err(|_| {
                    format!(
                        "Failed to resolve relative path: {}",
                        relative_to.log_color_highlight()
                    )
                })?;

            let source = fs::absolute_lexical_path_from_base_dir(
                Path::new(url_string),
                &absolute_relative_to,
            );
            Url::from_file_path(&source).map_err(|_| {
                format!(
                    "Failed to convert source ({}) to URL",
                    source.log_color_highlight(),
                )
            })
        })?;

        let source_path_scheme = url.scheme();
        let supported_schemes = ["http", "https", "file", ""];
        if !supported_schemes.contains(&source_path_scheme) {
            return Err(format!(
                "Unsupported source path scheme: {}, supported schemes {}:",
                source_path_scheme.log_color_highlight(),
                supported_schemes.join(", ")
            ));
        }
        Ok(Self(url))
    }

    pub fn as_url(&self) -> &Url {
        &self.0
    }

    pub fn into_url(self) -> Url {
        self.0
    }
}

pub type PluginInstallation = app_raw::PluginInstallation;

/// Error message for a template inherited through multiple template paths by `consumer`.
fn multiple_template_paths_error(
    consumer: &str,
    layer: &ComponentLayerId,
    first_path: &[ComponentLayerId],
    second_path: &[ComponentLayerId],
) -> String {
    let render_path = |path: &[ComponentLayerId]| {
        path.iter()
            .filter_map(|id| id.template_name())
            .dedup()
            .join(" -> ")
    };
    format!(
        "Template {} is inherited by {} through multiple paths: {} and {}. Remove one of the references.",
        layer.name().log_color_highlight(),
        consumer.log_color_highlight(),
        render_path(first_path).log_color_highlight(),
        render_path(second_path).log_color_highlight(),
    )
}

/// Checks that the templates listed by an agent or a tool do not inherit a template through
/// multiple paths, as it is required for components.
fn check_template_list_ancestry(
    component_layer_store: &Store<ComponentLayer>,
    consumer: &str,
    template_names: &[String],
) -> anyhow::Result<()> {
    let roots = template_names
        .iter()
        .map(|name| ComponentLayerId::TemplateCustomPresets(name.clone()))
        .collect::<Vec<_>>();
    match component_layer_store.check_single_path_ancestry(&roots) {
        Ok(()) => Ok(()),
        Err(StoreGetValueError::MultipleParentPaths {
            layer,
            first_path,
            second_path,
        }) => Err(anyhow!(multiple_template_paths_error(
            consumer,
            &layer,
            &first_path,
            &second_path
        ))),
        Err(err) => Err(anyhow!(err.to_string())),
    }
}

mod app_builder;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanResult {
    pub cleaned: bool,
}

impl NoTextOutput for CleanResult {}
impl TextOutput for CleanResult {}

impl StructuredOutput for CleanResult {
    const KIND: &'static str = "clean";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildResult {
    pub built: bool,
    pub components: Vec<BuildComponentSize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildPreset {
    pub layer: String,
    pub selections: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildComponentSize {
    pub component_name: ComponentName,
    pub preset: Vec<BuildPreset>,
    pub raw_bytes: u64,
    pub gzip_bytes: Option<u64>,
    pub delta_bytes: Option<i64>,
}

impl BuildComponentSize {
    fn preset_label(&self) -> String {
        let selections = self
            .preset
            .iter()
            .map(|preset| preset.selections.join(", "));
        let labels = selections.unique().collect::<Vec<_>>();
        if labels.is_empty() {
            "none".to_string()
        } else {
            labels.join(" + ")
        }
    }
}

impl BuildResult {
    pub fn render(&self) -> String {
        use crate::model::text_format::format_decimal_size;
        use std::fmt::Write;

        let Some(first) = self.components.first() else {
            return String::new();
        };
        let label = first.preset_label();
        let mixed = self
            .components
            .iter()
            .any(|row| row.preset_label() != label);
        let preset = if mixed { "mixed".to_string() } else { label };
        let noun = if self.components.len() == 1 {
            "component"
        } else {
            "components"
        };
        let mut text = format!(
            "Built {} {noun} (preset: {preset})\n",
            self.components.len()
        );
        for row in &self.components {
            let change = match row.delta_bytes {
                None => "new".to_string(),
                Some(0) => "unchanged".to_string(),
                Some(delta) => format!(
                    "{}{} since last build",
                    if delta < 0 { "-" } else { "+" },
                    format_decimal_size(&delta.unsigned_abs()),
                ),
            };
            let preset = if mixed {
                format!(" (preset: {})", row.preset_label())
            } else {
                String::new()
            };
            let gzip = row
                .gzip_bytes
                .map(|bytes| format!("  ({})", format_decimal_size(&bytes)))
                .unwrap_or_default();
            writeln!(
                text,
                "  {}{preset}  {}{gzip}  {change}",
                row.component_name,
                format_decimal_size(&row.raw_bytes)
            )
            .unwrap();
        }
        text
    }
}

impl TextOutput for BuildResult {
    fn log(&self) {
        let text = self.render();
        if !text.is_empty() {
            crate::log::logln(text.trim_end());
        }
    }
}

impl StructuredOutput for BuildResult {
    const KIND: &'static str = "build";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAppResult {
    pub created: bool,
    pub application_name: String,
    pub application_dir: PathBuf,
}

impl NoTextOutput for NewAppResult {}
impl TextOutput for NewAppResult {}

impl StructuredOutput for NewAppResult {
    const KIND: &'static str = "new";
}

#[cfg(test)]
mod test;

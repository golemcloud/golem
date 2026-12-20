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

            let partitioned = PartitionedAgentPresets::new(agent.presets.clone());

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
        let presets = PartitionedToolPresets::new(declaration.value.presets.clone());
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

        let presets = PartitionedToolPresets::new(declaration.value.presets.clone());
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

#[derive(Debug, Clone)]
struct PartitionedComponentPresets {
    custom_presets: IndexMap<String, ComponentLayerInput>,
    default_custom_preset: Option<String>,

    env_presets: IndexMap<String, ComponentLayerInput>,
}

#[derive(Debug, Clone)]
struct PartitionedAgentPresets {
    custom_presets: IndexMap<String, app_raw::AgentLayerProperties>,
    default_custom_preset: Option<String>,
    env_presets: IndexMap<String, app_raw::AgentLayerProperties>,
}

#[derive(Debug, Clone)]
struct PartitionedToolPresets {
    custom_presets: IndexMap<String, app_raw::ToolLayerProperties>,
    default_custom_preset: Option<String>,
    env_presets: IndexMap<String, app_raw::ToolLayerProperties>,
}

impl PartitionedToolPresets {
    fn new(presets: IndexMap<String, app_raw::ToolPreset>) -> Self {
        let mut default_custom_preset = None;
        let mut custom_presets = IndexMap::new();
        let mut env_presets = IndexMap::new();

        for (preset_name, preset) in presets {
            match preset_name.strip_prefix(APP_ENV_PRESET_PREFIX) {
                Some(env_name) => {
                    env_presets.insert(env_name.to_string(), preset.into_tool_layer_properties());
                }
                None => {
                    if preset.default == Some(app_raw::Marker) || default_custom_preset.is_none() {
                        default_custom_preset = Some(preset_name.clone());
                    }
                    custom_presets.insert(preset_name, preset.into_tool_layer_properties());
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

impl PartitionedAgentPresets {
    fn new(presets: IndexMap<String, app_raw::AgentPreset>) -> Self {
        let mut default_custom_preset = None;
        let mut custom_presets = IndexMap::new();
        let mut env_presets = IndexMap::new();

        for (preset_name, preset) in presets {
            match preset_name.strip_prefix(APP_ENV_PRESET_PREFIX) {
                Some(env_name) => {
                    env_presets.insert(env_name.to_string(), preset.into_agent_layer_properties());
                }
                None => {
                    if preset.default == Some(app_raw::Marker) || default_custom_preset.is_none() {
                        default_custom_preset = Some(preset_name.clone());
                    }
                    custom_presets.insert(preset_name, preset.into_agent_layer_properties());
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

impl PartitionedComponentPresets {
    fn new(presets: IndexMap<String, app_raw::ComponentPreset>) -> Self {
        let mut default_custom_preset = None;
        let mut custom_presets = IndexMap::new();
        let mut env_presets = IndexMap::new();

        for (preset_name, preset) in presets {
            match preset_name.strip_prefix(APP_ENV_PRESET_PREFIX) {
                Some(env_name) => {
                    env_presets.insert(
                        env_name.to_string(),
                        preset.into_component_layer_properties().into(),
                    );
                }
                None => {
                    if preset.default == Some(app_raw::Marker) || default_custom_preset.is_none() {
                        default_custom_preset = Some(preset_name.clone());
                    }
                    custom_presets
                        .insert(preset_name, preset.into_component_layer_properties().into());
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
                } else if selector.presets.is_empty() {
                    select_default_preset()?
                } else {
                    let mut selected_presets = Vec::new();
                    let mut selected_properties = Vec::new();
                    for preset in &selector.presets {
                        if let Some(properties) = presets.get(&preset.0) {
                            selected_presets.push(preset);
                            selected_properties.push((properties, Some(preset.0.clone())));
                        }
                    }

                    if selected_presets.is_empty() {
                        select_default_preset()?
                    } else {
                        (
                            selected_properties,
                            Some(selected_presets.iter().map(|p| &p.0).join(", ")),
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
                    let selected = selector
                        .presets
                        .iter()
                        .filter_map(|preset_name| {
                            presets
                                .get(preset_name.0.as_str())
                                .map(|preset| (preset, preset_name.0.as_str()))
                        })
                        .collect::<Vec<_>>();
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
                    let selected = selector
                        .presets
                        .iter()
                        .filter_map(|preset_name| {
                            presets
                                .get(preset_name.0.as_str())
                                .map(|preset| (preset, preset_name.0.as_str()))
                        })
                        .collect::<Vec<_>>();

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

mod app_builder {
    use super::ResourceDefinitionCreation;
    use super::ResourceName;
    use super::{
        ToolEntityPath, ToolName, ToolValidationCode, ToolValidationIssue, ToolValidationPhase,
        add_tool_issues, multiple_template_paths_error,
    };
    use crate::app::edit;
    use crate::fuzzy::FuzzySearch;
    use crate::log::LogColorize;
    use crate::model::app::{
        APP_ENV_PRESET_PREFIX, Application, ApplicationPreload, BridgeSdks, ComponentDependency,
        ComponentLayer, ComponentLayerApplyContext, ComponentLayerId, ComponentLayerPropertiesKind,
        ComponentPresetSelector, ComponentProperties, PartitionedComponentPresets,
        ResolvedComponentLayers, SubjectSource, TEMP_DIR, WithSource,
    };
    use crate::model::app_raw;
    use crate::model::cascade::error::StoreGetValueError;
    use crate::model::cascade::property::Property;
    use crate::model::cascade::store::Store;
    use crate::model::http_api::HttpApiDeploymentDeployProperties;
    use crate::model::language::GuestLanguage;
    use crate::model::mcp::{McpDeploymentAgentOptions, McpDeploymentDeployProperties};
    use crate::validation::{ValidatedResult, ValidationBuilder};
    use crate::{fs, fuzzy};
    use colored::Colorize;
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::application::ApplicationName;
    use golem_common::model::component::ComponentName;
    use golem_common::model::deployment::DeploymentRetryPolicyDefault;
    use golem_common::model::domain_registration::Domain;
    use golem_common::model::environment::EnvironmentName;
    use golem_common::model::http_api_deployment::{
        HttpApiDeploymentAgentOptions, HttpApiDeploymentAgentSecurity, HttpApiDeploymentCreation,
        HttpApiDeploymentScheme, SecuritySchemeAgentSecurity, TestSessionHeaderAgentSecurity,
    };
    use golem_common::model::tool::DEFAULT_TOOLS;
    use golem_common::model::tool_middleware::ToolMiddlewareName;
    use golem_common::schema::config::{ConfigCatalogSources, ConfigOrigin};
    use indexmap::IndexMap;
    use itertools::Itertools;
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map};
    use std::fmt::Debug;
    use std::path::{Path, PathBuf};

    // Load full manifest EXCEPT environments
    pub fn build_application(
        root_dir: PathBuf,
        application_name: WithSource<ApplicationName>,
        environments: BTreeMap<EnvironmentName, app_raw::Environment>,
        local_server: Option<WithSource<app_raw::LocalServer>>,
        component_presets: ComponentPresetSelector,
        apps: Vec<app_raw::ApplicationWithSource>,
    ) -> ValidatedResult<Application> {
        AppBuilder::build_app(
            root_dir,
            application_name,
            environments,
            local_server,
            component_presets,
            apps,
        )
    }

    // Load manifest fields needed before full application loading.
    pub fn build_application_preload(
        apps: &[app_raw::ApplicationWithSource],
    ) -> ValidatedResult<ApplicationPreload> {
        AppBuilder::build_application_preload(apps)
    }

    #[derive(Debug, PartialEq, Eq, Hash)]
    enum UniqueSourceCheckedEntityKey {
        App,
        Include,
        CustomCommand(String),
        Template(String),
        Component(ComponentName),
        Agent(AgentTypeName),
        Tool(ToolName),
        ToolMiddleware(ToolMiddlewareName),
        Environment(EnvironmentName),
        ToolReleases(EnvironmentName),
        ToolMiddlewareReleases(EnvironmentName),
        SecretDefaults(EnvironmentName),
        RetryPolicyDefaults(EnvironmentName),
        ResourceDefaults(EnvironmentName),
        McpImports(EnvironmentName),
        Bridge,
        LocalServer,
        Version,
    }

    impl UniqueSourceCheckedEntityKey {
        fn manifest_path(&self) -> Vec<&str> {
            match self {
                Self::App => vec!["app"],
                Self::Include => vec!["includes"],
                Self::CustomCommand(name) => vec!["customCommands", name],
                Self::Template(name) => vec!["componentTemplates", name],
                Self::Component(name) => vec!["components", name.as_str()],
                Self::Agent(name) => vec!["agents", &name.0],
                Self::Tool(name) => vec!["tools", name.as_str()],
                Self::ToolMiddleware(name) => vec!["tools", "middleware", name.as_str()],
                Self::Environment(name) => vec!["environments", &name.0],
                Self::ToolReleases(name) => vec!["toolReleases", &name.0],
                Self::ToolMiddlewareReleases(name) => vec!["toolMiddlewareReleases", &name.0],
                Self::SecretDefaults(name) => vec!["secretDefaults", &name.0],
                Self::RetryPolicyDefaults(name) => vec!["retryPolicyDefaults", &name.0],
                Self::ResourceDefaults(name) => vec!["resourceDefaults", &name.0],
                Self::McpImports(name) => vec!["mcp", "imports", &name.0],
                Self::Bridge => vec!["bridge"],
                Self::LocalServer => vec!["localServer"],
                Self::Version => vec!["version"],
            }
        }

        fn entity_kind(&self) -> &'static str {
            let property = "Property";
            match self {
                UniqueSourceCheckedEntityKey::App => property,
                UniqueSourceCheckedEntityKey::Include => property,
                UniqueSourceCheckedEntityKey::CustomCommand(_) => "Custom command",
                UniqueSourceCheckedEntityKey::Template(_) => "Template",
                UniqueSourceCheckedEntityKey::Component(_) => "Component",
                UniqueSourceCheckedEntityKey::Agent(_) => "Agent",
                UniqueSourceCheckedEntityKey::Tool(_) => "Tool",
                UniqueSourceCheckedEntityKey::ToolMiddleware(_) => "Tool middleware",
                UniqueSourceCheckedEntityKey::Environment(_) => "Environment",
                UniqueSourceCheckedEntityKey::ToolReleases(_) => property,
                UniqueSourceCheckedEntityKey::ToolMiddlewareReleases(_) => property,
                UniqueSourceCheckedEntityKey::SecretDefaults(_) => property,
                UniqueSourceCheckedEntityKey::RetryPolicyDefaults(_) => property,
                UniqueSourceCheckedEntityKey::ResourceDefaults(_) => property,
                UniqueSourceCheckedEntityKey::McpImports(_) => property,
                UniqueSourceCheckedEntityKey::Bridge => "Bridge",
                UniqueSourceCheckedEntityKey::LocalServer => property,
                UniqueSourceCheckedEntityKey::Version => property,
            }
        }

        fn entity_name(self) -> String {
            match self {
                UniqueSourceCheckedEntityKey::App => "app".log_color_highlight().to_string(),
                UniqueSourceCheckedEntityKey::Include => {
                    "include".log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::CustomCommand(command_name) => {
                    command_name.log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::Template(template_name) => {
                    template_name.as_str().log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::Component(component_name) => {
                    component_name.as_str().log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::Agent(agent_id) => {
                    agent_id.0.log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::Tool(tool_name) => {
                    tool_name.as_str().log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::ToolMiddleware(name) => {
                    name.as_str().log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::Environment(environment_name) => {
                    environment_name.0.log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::ToolReleases(environment_name) => {
                    format!(
                        "{}.{}",
                        "toolReleases".log_color_highlight(),
                        environment_name.0.log_color_highlight()
                    )
                }
                UniqueSourceCheckedEntityKey::ToolMiddlewareReleases(environment_name) => format!(
                    "{}.{}",
                    "toolMiddlewareReleases".log_color_highlight(),
                    environment_name.0.log_color_highlight()
                ),
                UniqueSourceCheckedEntityKey::SecretDefaults(environment_name) => {
                    format!(
                        "{}.{}",
                        "secretDefaults".log_color_highlight(),
                        environment_name.0.log_color_highlight()
                    )
                }
                UniqueSourceCheckedEntityKey::RetryPolicyDefaults(environment_name) => {
                    format!(
                        "{}.{}",
                        "retryPolicyDefaults".log_color_highlight(),
                        environment_name.0.log_color_highlight()
                    )
                }
                UniqueSourceCheckedEntityKey::ResourceDefaults(environment_name) => {
                    format!(
                        "{}.{}",
                        "resourceDefaults".log_color_highlight(),
                        environment_name.0.log_color_highlight()
                    )
                }
                UniqueSourceCheckedEntityKey::McpImports(environment_name) => {
                    format!("mcp.imports.{}", environment_name.0)
                        .log_color_highlight()
                        .to_string()
                }
                UniqueSourceCheckedEntityKey::Bridge => "bridge".log_color_highlight().to_string(),
                UniqueSourceCheckedEntityKey::LocalServer => {
                    "localServer".log_color_highlight().to_string()
                }
                UniqueSourceCheckedEntityKey::Version => {
                    "version".log_color_highlight().to_string()
                }
            }
        }
    }

    pub(super) fn resolve_http_api_domain(
        validation: &mut ValidationBuilder,
        deployment: &app_raw::HttpApiDeployment,
        environment_name: &EnvironmentName,
        environment: Option<&app_raw::Environment>,
        local_server: Option<&WithSource<app_raw::LocalServer>>,
        source: &Path,
    ) -> Option<Domain> {
        resolve_deployment_domain(
            validation,
            deployment.domain.as_ref(),
            deployment.subdomain.as_ref(),
            environment_name,
            environment,
            local_server.map(|local_server| &local_server.value),
            |local_server| local_server.and_then(|local_server| local_server.custom_request_port),
            crate::config::DEFAULT_LOCAL_CUSTOM_REQUEST_PORT,
            crate::config::CLOUD_HTTP_API_DOMAIN,
            "HTTP API",
            source,
        )
    }

    fn resolve_http_api_scheme(
        validation: &mut ValidationBuilder,
        scheme: Option<HttpApiDeploymentScheme>,
        environment_name: &EnvironmentName,
        environment: Option<&app_raw::Environment>,
        source: &Path,
    ) -> Option<HttpApiDeploymentScheme> {
        if let Some(scheme) = scheme {
            return Some(scheme);
        }

        match environment.and_then(|environment| environment.server.as_ref()) {
            Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Cloud)) => {
                Some(HttpApiDeploymentScheme::Https)
            }
            Some(app_raw::Server::Custom(_)) => {
                validation.add_error(format!(
                    "HTTP API deployment in {} for custom server environment {} must define an explicit {}. The scheme is not inferred from the custom server management URL.",
                    source.display().to_string().log_color_highlight(),
                    environment_name.0.log_color_highlight(),
                    "scheme".log_color_highlight(),
                ));
                None
            }
            Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Local)) | None => {
                Some(HttpApiDeploymentScheme::Http)
            }
        }
    }

    fn resolve_mcp_domain(
        validation: &mut ValidationBuilder,
        deployment: &app_raw::McpDeployment,
        environment_name: &EnvironmentName,
        environment: Option<&app_raw::Environment>,
        local_server: Option<&WithSource<app_raw::LocalServer>>,
        source: &Path,
    ) -> Option<Domain> {
        resolve_deployment_domain(
            validation,
            deployment.domain.as_ref(),
            deployment.subdomain.as_ref(),
            environment_name,
            environment,
            local_server.map(|local_server| &local_server.value),
            |local_server| local_server.and_then(|local_server| local_server.mcp_port),
            crate::config::DEFAULT_LOCAL_MCP_PORT,
            crate::config::CLOUD_MCP_DOMAIN,
            "MCP",
            source,
        )
    }

    fn resolve_deployment_domain(
        validation: &mut ValidationBuilder,
        domain: Option<&app_raw::DeploymentDomain>,
        subdomain: Option<&app_raw::DeploymentSubdomain>,
        environment_name: &EnvironmentName,
        environment: Option<&app_raw::Environment>,
        local_server: Option<&app_raw::LocalServer>,
        local_port: impl Fn(Option<&app_raw::LocalServer>) -> Option<u16>,
        default_local_port: u16,
        cloud_domain: &str,
        deployment_kind: &str,
        source: &Path,
    ) -> Option<Domain> {
        match (domain, subdomain) {
            (Some(domain), None) => {
                let domain = Domain(domain.as_str().to_string());
                match domain.canonical() {
                    Ok(canonical) if canonical == domain => Some(domain),
                    Ok(canonical) => {
                        validation.add_error(format!(
                            "{} deployment domain {} in {} must be written in its canonical spelling: {}",
                            deployment_kind,
                            domain.0.log_color_highlight(),
                            source.display().to_string().log_color_highlight(),
                            canonical.0.log_color_highlight(),
                        ));
                        None
                    }
                    Err(_) => {
                        validation.add_error(format!(
                            "{} deployment domain {} in {} is not a valid domain",
                            deployment_kind,
                            domain.0.log_color_highlight(),
                            source.display().to_string().log_color_highlight(),
                        ));
                        None
                    }
                }
            }
            (None, Some(subdomain)) => {
                let label = subdomain.as_str();
                if !is_valid_deployment_subdomain(label) {
                    validation.add_error(invalid_deployment_subdomain_error(label, source));
                    return None;
                }

                let Some(environment) = environment else {
                    validation.add_error(format!(
                        "Cannot resolve {} deployment subdomain {} in {} because environment {} is not defined.",
                        deployment_kind,
                        label.log_color_highlight(),
                        source.display().to_string().log_color_highlight(),
                        environment_name.0.log_color_highlight(),
                    ));
                    return None;
                };

                let resolved_domain = match environment.server.as_ref() {
                    Some(app_raw::Server::Custom(_)) => {
                        validation.add_error(format!(
                            "Cannot use {} deployment subdomain {} in {} for custom server environment {}. Use the {} field with a full domain instead.",
                            deployment_kind,
                            label.log_color_highlight(),
                            source.display().to_string().log_color_highlight(),
                            environment_name.0.log_color_highlight(),
                            "domain".log_color_highlight(),
                        ));
                        return None;
                    }
                    Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Cloud)) => {
                        Domain(format!("{label}.{cloud_domain}"))
                    }
                    Some(app_raw::Server::Builtin(app_raw::BuiltinServer::Local)) | None => {
                        let local_port = local_port(local_server).unwrap_or(default_local_port);
                        Domain(format!("{label}.localhost:{}", local_port))
                    }
                };

                Some(resolved_domain)
            }
            (Some(_), Some(subdomain)) => {
                validation.add_error(format!(
                    "Deployment in {} cannot define both {} and {}. Use {} for a full domain, or {} for a built-in local/cloud server subdomain.",
                    source.display().to_string().log_color_highlight(),
                    "domain".log_color_highlight(),
                    "subdomain".log_color_highlight(),
                    "domain".log_color_highlight(),
                    "subdomain".log_color_highlight(),
                ));
                if !is_valid_deployment_subdomain(subdomain.as_str()) {
                    validation.add_error(invalid_deployment_subdomain_error(
                        subdomain.as_str(),
                        source,
                    ));
                }
                None
            }
            (None, None) => {
                validation.add_error(format!(
                    "Deployment in {} must define either {} or {}.",
                    source.display().to_string().log_color_highlight(),
                    "domain".log_color_highlight(),
                    "subdomain".log_color_highlight(),
                ));
                None
            }
        }
    }

    fn is_valid_deployment_subdomain(label: &str) -> bool {
        !label.is_empty()
            && label.len() <= 63
            && label
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
            && label
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
            && label
                .chars()
                .last()
                .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
    }

    fn invalid_deployment_subdomain_error(label: &str, source: &Path) -> String {
        format!(
            "Invalid deployment subdomain {} in {}. Use a single lowercase DNS label without dots, ports, or URL schemes.",
            label.log_color_highlight(),
            source.display().to_string().log_color_highlight(),
        )
    }

    #[derive(Default)]
    struct AppBuilder {
        // For environment build
        app: Option<WithSource<ApplicationName>>,
        default_environment_names: BTreeSet<EnvironmentName>,
        environments: IndexMap<EnvironmentName, app_raw::Environment>,
        local_server: Option<WithSource<app_raw::LocalServer>>,
        deployment_domain_local_server: Option<WithSource<app_raw::LocalServer>>,
        version: Option<WithSource<app_raw::AppVersionSource>>,

        // "Consts" for component templating
        app_root_dir_str: String,
        golem_temp_dir_str: String,
        cargo_workspace_mode: bool,
        development_roots: BTreeMap<PathBuf, (PathBuf, Option<String>)>,

        // For app build
        include: Vec<String>,
        custom_commands: HashMap<String, WithSource<Vec<app_raw::ExternalCommand>>>,
        clean: Vec<WithSource<String>>,

        raw_component_names: HashSet<String>,
        component_names_to_source_and_dir: BTreeMap<ComponentName, (PathBuf, Option<PathBuf>)>,
        // Every custom preset name defined by any component, component template,
        // or agent (env-scoped `app-env:` presets excluded), so environment preset
        // references can be validated. Populated as those parts are processed, via
        // `record_selectable_presets`.
        custom_preset_names: BTreeSet<String>,
        component_layer_store: Store<ComponentLayer>,

        components:
            BTreeMap<ComponentName, WithSource<(ComponentProperties, ResolvedComponentLayers)>>,
        agents: BTreeMap<AgentTypeName, WithSource<app_raw::Agent>>,
        tool_declarations: BTreeMap<ToolName, WithSource<app_raw::ToolDeclaration>>,
        default_tools: BTreeSet<ToolName>,
        tool_middleware_declarations:
            BTreeMap<ToolMiddlewareName, WithSource<app_raw::ToolMiddlewareDeclaration>>,
        tool_releases:
            BTreeMap<EnvironmentName, WithSource<IndexMap<String, app_raw::PublishTool>>>,
        tool_middleware_releases:
            BTreeMap<EnvironmentName, WithSource<IndexMap<String, app_raw::PublishTool>>>,

        http_api_deployments: BTreeMap<
            EnvironmentName,
            BTreeMap<Domain, WithSource<HttpApiDeploymentDeployProperties>>,
        >,

        mcp_deployments:
            BTreeMap<EnvironmentName, BTreeMap<Domain, WithSource<McpDeploymentDeployProperties>>>,
        mcp_imports: BTreeMap<EnvironmentName, WithSource<Vec<app_raw::McpImport>>>,

        config_catalogs: BTreeMap<EnvironmentName, ConfigCatalogSources>,

        bridge_sdks: WithSource<BridgeSdks>,

        agent_secret_defaults: BTreeMap<EnvironmentName, WithSource<app_raw::JsonObject>>,

        retry_policy_defaults:
            BTreeMap<EnvironmentName, BTreeMap<String, WithSource<DeploymentRetryPolicyDefault>>>,

        resource_definition_defaults: BTreeMap<
            EnvironmentName,
            BTreeMap<ResourceName, WithSource<ResourceDefinitionCreation>>,
        >,

        all_sources: BTreeSet<PathBuf>,
        environment_sources: BTreeMap<EnvironmentName, PathBuf>,
        declaration_sources: BTreeMap<Vec<String>, PathBuf>,
        entity_sources: HashMap<UniqueSourceCheckedEntityKey, Vec<PathBuf>>,
    }

    impl AppBuilder {
        // NOTE: build_app receives preloaded application fields, so flows that do not otherwise
        //       need the full manifest are not blocked by high-level validation errors,
        //       and we do not "steal" manifest loading logs from those which do use the manifest fully.
        fn build_app(
            app_root_dir: PathBuf,
            application_name: WithSource<ApplicationName>,
            environments: BTreeMap<EnvironmentName, app_raw::Environment>,
            local_server: Option<WithSource<app_raw::LocalServer>>,
            component_presets: ComponentPresetSelector,
            apps: Vec<app_raw::ApplicationWithSource>,
        ) -> ValidatedResult<Application> {
            let mut validation = ValidationBuilder::default();
            let mut builder = Self {
                environments: environments.clone().into_iter().collect(),
                deployment_domain_local_server: local_server,
                ..Self::default()
            };

            match Ok::<&PathBuf, anyhow::Error>(&app_root_dir).and_then(|app_root_dir| {
                Ok((
                    fs::path_to_str(app_root_dir).map(|path| path.to_string())?,
                    fs::path_to_str(&app_root_dir.join(TEMP_DIR)).map(|path| path.to_string())?,
                    edit::cargo_toml::is_workspace_manifest(
                        &fs::read_to_string(app_root_dir.join("Cargo.toml")).unwrap_or_default(),
                    )
                    .unwrap_or(false),
                ))
            }) {
                Ok((app_root_dir_str, golem_temp_dir_str, cargo_workspace_mode)) => {
                    builder.app_root_dir_str = app_root_dir_str;
                    builder.golem_temp_dir_str = golem_temp_dir_str;
                    builder.cargo_workspace_mode = cargo_workspace_mode;
                }
                Err(err) => {
                    return ValidatedResult::from_error(format!(
                        "Failed to get app root directory: {}",
                        err
                    ));
                }
            }

            for app in apps {
                builder.add_raw_app(&mut validation, app);
            }
            for catalog in builder.config_catalogs.values() {
                if let Err(error) = catalog.validate() {
                    validation.add_error(error.to_string());
                }
            }
            builder.add_default_tools(&component_presets.environment);

            builder.validate_environment_preset_references(&mut validation);
            builder.validate_selected_preset_references(&mut validation, &component_presets);
            builder.resolve_and_validate_components(
                &mut validation,
                &component_presets,
                &application_name.value,
            );
            builder.validate_unique_sources(&mut validation);
            builder.validate_tool_release_configuration(&mut validation);
            builder.validate_http_api_deployments(&mut validation, &environments);
            builder.validate_deployment_domain_kinds(&mut validation);
            builder.validate_mcp_imports(&mut validation, &environments);

            validation.build(Application {
                app_root_dir,
                app_root_dir_str: builder.app_root_dir_str,
                golem_temp_dir_str: builder.golem_temp_dir_str,
                cargo_workspace_mode: builder.cargo_workspace_mode,
                development_roots: builder.development_roots,
                environments,
                environment_sources: builder.environment_sources,
                deployment_domain_local_server: builder
                    .deployment_domain_local_server
                    .or(builder.local_server),
                component_preset_selector: component_presets,
                application_name,
                all_sources: builder.all_sources,
                declaration_sources: builder.declaration_sources,
                components: builder.components,
                agents: builder.agents,
                package_agent_defaults: BTreeMap::new(),
                tool_declarations: builder.tool_declarations,
                default_tools: builder.default_tools,
                tool_middleware_declarations: builder.tool_middleware_declarations,
                tool_releases: builder.tool_releases,
                tool_middleware_releases: builder.tool_middleware_releases,
                component_layer_store: builder.component_layer_store,
                custom_commands: builder.custom_commands,
                clean: builder.clean,
                http_api_deployments: builder.http_api_deployments,
                mcp_deployments: builder.mcp_deployments,
                mcp_imports: builder.mcp_imports,
                config_catalogs: builder.config_catalogs,
                agent_secrets_defaults: builder.agent_secret_defaults,
                retry_policy_defaults: builder.retry_policy_defaults,
                resource_definition_defaults: builder.resource_definition_defaults,
                bridge_sdks: builder.bridge_sdks,
            })
        }

        // NOTE: Unlike build_app, here we do not consume the source apps, so they can be
        //       used for build_app. For more info on this separation, see build_app.
        fn build_application_preload(
            apps: &[app_raw::ApplicationWithSource],
        ) -> ValidatedResult<ApplicationPreload> {
            let mut builder = Self::default();
            let mut validation = ValidationBuilder::default();

            for app in apps {
                builder.add_raw_app_preload_only(&mut validation, app);
            }

            builder.validate_unique_sources(&mut validation);

            if builder.default_environment_names.len() > 1 {
                validation.add_error(format!(
                    "Only one environment can be marked as default! Environments marked as default: {}",
                    builder.default_environment_names
                        .iter()
                        .map(|pn| pn.0.log_color_highlight())
                        .join(", ")
                ));
            } else if builder.default_environment_names.is_empty() {
                match builder.environments.len() {
                    0 => {
                        validation
                            .add_error("At least one environment has to be defined!".to_string());
                    }
                    _ => {
                        builder.environments.iter_mut().next().unwrap().1.default =
                            Some(app_raw::Marker);
                    }
                }
            }

            let application_name = match builder.app {
                Some(application_name) => application_name,
                None => {
                    validation.add_error(
                        format!(
                            "Application name not found. Please specify it in you root {} application manifest with the `{}` property!",
                            "golem.yaml".log_color_highlight(),
                            "app".log_color_highlight(),
                        ),
                    );
                    WithSource::new(
                        "<unknown>".into(),
                        ApplicationName("<undefined>".to_string()),
                    )
                }
            };

            validation.build(ApplicationPreload {
                application_name,
                environments: builder.environments.into_iter().collect(),
                local_server: builder.local_server,
                version: builder.version,
            })
        }

        /// Selects initial caller names without declaring or registering tools.
        fn add_default_tools(&mut self, selected_environment: &EnvironmentName) {
            let Some(environment) = self.environments.get(selected_environment) else {
                return;
            };
            let environment_tools = environment.tools.as_ref();
            let default_tools = super::selected_default_tools(
                environment_tools.and_then(|tools| tools.defaults.as_ref()),
                DEFAULT_TOOLS,
            );
            for default_tool in default_tools {
                let tool_name = ToolName::try_from(default_tool.name)
                    .expect("default tool names are valid tool names");
                self.default_tools.insert(tool_name);
            }
        }

        fn add_entity_source(&mut self, key: UniqueSourceCheckedEntityKey, source: &Path) -> bool {
            self.add_declaration_source(&key.manifest_path(), source);
            let sources = self.entity_sources.entry(key).or_default();
            let is_first = sources.is_empty();
            sources.push(source.to_path_buf());
            is_first
        }

        fn add_declaration_source(&mut self, path: &[&str], source: &Path) {
            self.declaration_sources
                .entry(path.iter().map(|part| (*part).to_string()).collect())
                .or_insert_with(|| source.to_path_buf());
        }

        fn add_raw_app(
            &mut self,
            validation: &mut ValidationBuilder,
            app: app_raw::ApplicationWithSource,
        ) {
            validation.with_context(
                vec![("source", app.source.to_string_lossy().to_string())],
                |validation| {
                    let app_source_dir = fs::parent_or_err(&app.source).expect("Failed to get parent");
                    if !app.package_source {
                        self.all_sources.insert(app.source.clone());
                    }
                    if let Some(root) = app.development_root {
                        self.development_roots.insert(app.source.clone(), root);
                    }

                    for (key, present) in [
                        (UniqueSourceCheckedEntityKey::App, app.application.app.is_some()),
                        (UniqueSourceCheckedEntityKey::LocalServer, app.application.local_server.is_some()),
                        (UniqueSourceCheckedEntityKey::Version, app.application.version.is_some()),
                    ] {
                        if present {
                            self.add_declaration_source(&key.manifest_path(), &app.source);
                        }
                    }
                    if app.application.package.is_some() {
                        self.add_declaration_source(&["package"], &app.source);
                    }
                    for name in app.application.packages.keys() {
                        self.add_declaration_source(&["packages", name], &app.source);
                    }
                    for environment_name in app.application.environments.keys() {
                        if let Ok(environment_name) = environment_name.parse::<EnvironmentName>() {
                            self.add_declaration_source(
                                &UniqueSourceCheckedEntityKey::Environment(environment_name.clone()).manifest_path(),
                                &app.source,
                            );
                            self.environment_sources
                                .entry(environment_name)
                                .or_insert_with(|| app.source.clone());
                        }
                    }

                    if !app.application.includes.is_empty()
                        && self
                        .add_entity_source(UniqueSourceCheckedEntityKey::Include, &app.source)
                    {
                        self.include = app.application.includes;
                    }

                    for (template_name, template) in app.application.component_templates {
                        if self.add_entity_source(
                            UniqueSourceCheckedEntityKey::Template(template_name.clone()),
                            &app.source,
                        ) {
                            self.add_component_template(
                                validation,
                                &app.source,
                                template_name,
                                template,
                            );
                        }
                    }

                    for (component_name, component) in app.application.components {
                        let component_name = match ComponentName::try_from(component_name.as_str())
                        {
                            Ok(component_name) => component_name,
                            Err(err) => {
                                validation.add_error(format!(
                                    "Invalid component name: {}. {}",
                                    component_name.log_color_error_highlight(),
                                    err
                                ));
                                ComponentName(component_name)
                            }
                        };
                        let unique_key =
                            UniqueSourceCheckedEntityKey::Component(component_name.clone());
                        if self.add_entity_source(unique_key, &app.source) {
                            self.raw_component_names.insert(component_name.0.clone());
                            self.component_names_to_source_and_dir
                                .insert(component_name.clone(), (app.source.clone(), component.dir.as_ref().map(PathBuf::from)));
                            self.add_component(
                                validation,
                                &app.source,
                                component_name,
                                component,
                            );
                        }
                    }

                    for (agent_type_name, agent_properties) in app.application.agents {
                        let unique_key = UniqueSourceCheckedEntityKey::Agent(agent_type_name.clone());
                        if self.add_entity_source(unique_key, &app.source) {
                            self.record_selectable_presets(agent_properties.presets.keys());
                            self.agents.insert(
                                agent_type_name,
                                WithSource::new(app.source.clone(), agent_properties),
                            );
                        }
                    }

                    let mut tool_issues = Vec::new();
                    let (raw_tools, raw_middlewares) = app.application.tools.into_tools_and_middleware();
                    if let Some(raw_middlewares) = raw_middlewares {
                        match serde_json::from_value::<IndexMap<String, app_raw::ToolMiddlewareDeclaration>>(raw_middlewares) {
                            Ok(declarations) => for (raw_name, declaration) in declarations {
                                match ToolMiddlewareName::try_from(raw_name.as_str()) {
                                    Ok(name) => {
                                        let first = self.add_entity_source(UniqueSourceCheckedEntityKey::ToolMiddleware(name.clone()), &app.source);
                                        if declaration.component.is_some() && declaration.release.is_some() {
                                            validation.add_error(format!("Tool middleware {name} cannot specify both component and release in {}", app.source.display()));
                                        }
                                        if let Some(app_raw::ToolMiddlewareRegistrySubject::ByCoordinates(reference)) = &declaration.release
                                            && reference.name != name.as_str()
                                        {
                                            validation.add_error(format!("Tool middleware declaration {name} references release name {} in {}", reference.name, app.source.display()));
                                        }
                                        if first {
                                            self.record_selectable_presets(declaration.presets.keys());
                                            self.tool_middleware_declarations.insert(name, WithSource::new(app.source.clone(), declaration));
                                        }
                                    }
                                    Err(error) => validation.add_error(error),
                                }
                            },
                            Err(error) => validation.add_error(format!("Invalid tools.middleware declaration map in {}: {error}", app.source.display())),
                        }
                    }
                    for (raw_tool_name, raw_declaration) in raw_tools {

                        let tool_name = match ToolName::try_from(raw_tool_name.as_str()) {
                            Ok(tool_name) => tool_name,
                            Err(message) => {
                                tool_issues.push(ToolValidationIssue::error(
                                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                                    ToolValidationCode::InvalidName,
                                    ToolEntityPath::tool(&raw_tool_name, "tools"),
                                    Some(app.source.clone()),
                                    message,
                                ));
                                continue;
                            }
                        };

                        let unique_key = UniqueSourceCheckedEntityKey::Tool(tool_name.clone());
                        let is_first_source = self.add_entity_source(unique_key, &app.source);

                        let declaration = match serde_json::from_value::<app_raw::ToolDeclaration>(
                            raw_declaration,
                        ) {
                            Ok(declaration) => declaration,
                            Err(error) => {
                                tool_issues.push(ToolValidationIssue::error(
                                    ToolValidationPhase::StructuralMetadata,
                                    ToolValidationCode::InvalidDeclaration,
                                    ToolEntityPath::tool(&tool_name, "tools"),
                                    Some(app.source.clone()),
                                    format!("Invalid tool declaration: {error}"),
                                ));
                                continue;
                            }
                        };

                        if is_first_source {
                            self.record_selectable_presets(declaration.presets.keys());
                            self.tool_declarations.insert(
                                tool_name,
                                WithSource::new(app.source.clone(), declaration),
                            );
                        }
                    }
                    add_tool_issues(validation, tool_issues);

                    for (command_name, command) in app.application.custom_commands {
                        if self.add_entity_source(
                            UniqueSourceCheckedEntityKey::CustomCommand(command_name.clone()),
                            &app.source,
                        ) {
                            self.custom_commands.insert(
                                command_name,
                                WithSource::new(app_source_dir.to_path_buf(), command),
                            );
                        }
                    }

                    self.clean.extend(
                        app.application
                            .clean
                            .into_iter()
                            .map(|path| WithSource::new(app_source_dir.to_path_buf(), path)),
                    );

                    if let Some(http_api) = app.application.http_api {
                        for (environment, deployments) in http_api.deployments {
                            for api_deployment in deployments {
                                let Some(domain) = resolve_http_api_domain(
                                    validation,
                                    &api_deployment,
                                    &environment,
                                    self.environments.get(&environment),
                                    self.deployment_domain_local_server
                                        .as_ref()
                                        .or(self.local_server.as_ref()),
                                    &app.source,
                                ) else {
                                    continue;
                                };
                                let Some(scheme) = resolve_http_api_scheme(
                                    validation,
                                    api_deployment.scheme,
                                    &environment,
                                    self.environments.get(&environment),
                                    &app.source,
                                ) else {
                                    continue;
                                };

                                let deployments =
                                    self.http_api_deployments.entry(environment.clone()).or_default();

                                let agents = api_deployment.agents
                                    .into_iter()
                                    .map(|(k, v)|
                                        (
                                            k,
                                            HttpApiDeploymentAgentOptions {
                                                security: resolve_agent_security(validation, &v)
                                            }
                                        )
                                    )
                                    .collect();

                                let properties = HttpApiDeploymentDeployProperties {
                                    scheme,
                                    webhooks_prefix: HttpApiDeploymentCreation::normalize_webhooks_prefix(
                                        api_deployment
                                            .webhook_url
                                            .unwrap_or_else(HttpApiDeploymentCreation::default_webhooks_prefix),
                                    ),
                                    openapi_prefix: HttpApiDeploymentCreation::normalize_openapi_endpoint_prefix(api_deployment.openapi_endpoint.unwrap_or(HttpApiDeploymentCreation::default_openapi_endpoint_prefix())),
                                    agents,
                                };
                                match deployments.entry(domain) {
                                    btree_map::Entry::Vacant(entry) => {
                                        entry.insert(WithSource::new(app.source.to_path_buf(), properties));
                                    }
                                    btree_map::Entry::Occupied(mut entry) => {
                                        let domain = entry.key().clone();
                                        merge_http_api_deployment(
                                            validation,
                                            &environment,
                                            &domain,
                                            entry.get_mut(),
                                            &app.source,
                                            properties,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    if let Some(mcp) = app.application.mcp {
                        for (environment, imports) in mcp.imports {
                            if self.add_entity_source(
                                UniqueSourceCheckedEntityKey::McpImports(environment.clone()),
                                &app.source,
                            ) {
                                self.mcp_imports.insert(environment, WithSource::new(app.source.clone(), imports));
                            }
                        }
                        for (environment, deployments) in mcp.deployments {
                            for mcp_deployment in deployments {
                                let Some(domain) = resolve_mcp_domain(
                                    validation,
                                    &mcp_deployment,
                                    &environment,
                                    self.environments.get(&environment),
                                    self.deployment_domain_local_server
                                        .as_ref()
                                        .or(self.local_server.as_ref()),
                                    &app.source,
                                ) else {
                                    continue;
                                };

                                if mcp_deployment.agents.is_empty() && mcp_deployment.tools.is_empty() {
                                    validation.add_error(format!("MCP deployment in {} must contain at least one agent or tool", app.source.display()));
                                    continue;
                                }
                                if mcp_deployment.tools.values().any(|options| options.include.is_some() && options.exclude.is_some()) {
                                    validation.add_error(format!("MCP tool include and exclude are mutually exclusive in {}", app.source.display()));
                                    continue;
                                }
                                let mcp_deployments =
                                    self.mcp_deployments.entry(environment.clone()).or_default();

                                let agents = mcp_deployment.agents
                                    .into_iter()
                                    .map(|(k, v)| (k, McpDeploymentAgentOptions {
                                        security_scheme: v.security_scheme,
                                    }))
                                    .collect();
                                let tools = mcp_deployment.tools.into_iter().map(|(k, v)| (k, crate::model::mcp::McpDeploymentToolOptions {
                                    security_scheme: v.security_scheme,
                                    include: v.include,
                                    exclude: v.exclude,
                                })).collect();

                                let properties = McpDeploymentDeployProperties { agents, tools };
                                match mcp_deployments.entry(domain) {
                                    btree_map::Entry::Vacant(entry) => {
                                        entry.insert(WithSource::new(app.source.to_path_buf(), properties));
                                    }
                                    btree_map::Entry::Occupied(mut entry) => {
                                        let domain = entry.key().clone();
                                        merge_mcp_deployment(
                                            validation,
                                            &environment,
                                            &domain,
                                            entry.get_mut(),
                                            &app.source,
                                            properties,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    for (environment, tool_releases) in app.application.tool_releases {
                        if self.add_entity_source(
                            UniqueSourceCheckedEntityKey::ToolReleases(environment.clone()),
                            &app.source,
                        ) {
                            self.tool_releases.insert(
                                environment,
                                WithSource::new(app.source.to_path_buf(), tool_releases),
                            );
                        }
                    }

                    for (environment, releases) in app.application.tool_middleware_releases {
                        if self.add_entity_source(UniqueSourceCheckedEntityKey::ToolMiddlewareReleases(environment.clone()), &app.source) {
                            self.tool_middleware_releases.insert(environment, WithSource::new(app.source.to_path_buf(), releases));
                        }
                    }

                    for (environment, catalog) in app.application.config {
                        for name in catalog.entries().keys() {
                            self.add_declaration_source(&["config", &environment.0, name], &app.source);
                        }
                        let origin = ConfigOrigin {
                            file: app.source.clone(),
                            path: vec!["config".into(), environment.0.clone()],
                            layer: "catalog".into(),
                            package: None,
                        };
                        if let Err(error) = self.config_catalogs.entry(environment).or_default().add(&catalog, &origin) {
                            validation.add_error(error.to_string());
                        }
                    }

                    for (environment, environment_secret_defaults) in app.application.secret_defaults {
                        if self.add_entity_source(
                            UniqueSourceCheckedEntityKey::SecretDefaults(environment.clone()),
                            &app.source,
                        ) {
                            self.agent_secret_defaults.insert(
                                environment.clone(),
                                WithSource::new(app.source.to_path_buf(), environment_secret_defaults),
                            );
                        }
                    }

                    for (environment, env_retry_policy_defaults) in app.application.retry_policy_defaults {
                        if self.add_entity_source(
                            UniqueSourceCheckedEntityKey::RetryPolicyDefaults(environment.clone()),
                            &app.source,
                        ) {
                            for (retry_policy_name, retry_policy) in env_retry_policy_defaults {
                                let entry = self
                                    .retry_policy_defaults
                                    .entry(environment.clone())
                                    .or_default();
                                entry.insert(
                                    retry_policy_name.clone(),
                                    WithSource::new(
                                        app.source.to_path_buf(),
                                        DeploymentRetryPolicyDefault {
                                            name: retry_policy_name,
                                            priority: retry_policy.priority,
                                            predicate: retry_policy.predicate.into(),
                                            policy: retry_policy.policy.into(),
                                        },
                                    ),
                                );
                            }
                        }
                    }

                    for (environment, resource_defs) in app.application.resource_defaults {
                        if self.add_entity_source(
                            UniqueSourceCheckedEntityKey::ResourceDefaults(environment.clone()),
                            &app.source,
                        ) {
                            for (resource_name, resource) in resource_defs {
                                let entry = self
                                    .resource_definition_defaults
                                    .entry(environment.clone())
                                    .or_default();
                                entry.insert(
                                    resource_name.clone(),
                                    WithSource::new(
                                        app.source.to_path_buf(),
                                        ResourceDefinitionCreation {
                                            name: resource_name,
                                            limit: resource.limit,
                                            enforcement_action: resource.enforcement_action,
                                            unit: resource.unit,
                                            units: resource.units,
                                        },
                                    ),
                                );
                            }
                        }
                    }

                    if let Some(bridge) = app.application.bridge
                        && self
                            .add_entity_source(UniqueSourceCheckedEntityKey::Bridge, &app.source)
                        {
                            self.bridge_sdks = WithSource::new(
                                app_source_dir.to_path_buf(),
                                BridgeSdks::from_raw(bridge, app_source_dir, validation),
                            );
                        }
                });
        }

        fn add_raw_app_preload_only(
            &mut self,
            validation: &mut ValidationBuilder,
            app: &app_raw::ApplicationWithSource,
        ) {
            validation.with_context(
                vec![("source", app.source.to_string_lossy().to_string())],
                |validation| {
                    if let Some(app_name) = &app.application.app
                        && self.add_entity_source(UniqueSourceCheckedEntityKey::App, &app.source)
                    {
                        let app_name = match app_name.parse::<ApplicationName>() {
                            Ok(app_name) => app_name,
                            Err(err) => {
                                validation.add_error(format!(
                                    "Invalid application name: {}, {}",
                                    app_name.log_color_highlight(),
                                    err.log_color_error_highlight()
                                ));
                                ApplicationName(app_name.to_string())
                            }
                        };

                        self.app = Some(WithSource::new(app.source.clone(), app_name));
                    }

                    for (environment_name, environment) in &app.application.environments {
                        let environment_name = match environment_name.parse::<EnvironmentName>() {
                            Ok(environment_name) => environment_name,
                            Err(err) => {
                                validation.add_error(format!(
                                    "Invalid environment name: {}, {}",
                                    environment_name.log_color_highlight(),
                                    err.log_color_error_highlight()
                                ));
                                EnvironmentName(environment_name.clone())
                            }
                        };

                        if self.add_entity_source(
                            UniqueSourceCheckedEntityKey::Environment(environment_name.clone()),
                            &app.source,
                        ) {
                            if environment.default == Some(app_raw::Marker) {
                                self.default_environment_names
                                    .insert(environment_name.clone());
                            };

                            self.environments
                                .insert(environment_name.clone(), environment.clone());
                        }
                    }

                    if let Some(local_server) = &app.application.local_server {
                        match &self.local_server {
                            Some(existing) => validation.add_error(format!(
                                "{} {} is defined in multiple sources: {}, {}",
                                UniqueSourceCheckedEntityKey::LocalServer.entity_kind(),
                                UniqueSourceCheckedEntityKey::LocalServer.entity_name(),
                                existing.source.log_color_highlight(),
                                app.source.log_color_highlight()
                            )),
                            None => {
                                Self::validate_local_server(validation, local_server, &app.source);
                                self.local_server =
                                    Some(WithSource::new(app.source.clone(), local_server.clone()));
                            }
                        }
                    }

                    if let Some(version) = &app.application.version {
                        match &self.version {
                            Some(existing) => validation.add_error(format!(
                                "{} {} is defined in multiple sources: {}, {}",
                                UniqueSourceCheckedEntityKey::Version.entity_kind(),
                                UniqueSourceCheckedEntityKey::Version.entity_name(),
                                existing.source.log_color_highlight(),
                                app.source.log_color_highlight()
                            )),
                            None => {
                                self.version =
                                    Some(WithSource::new(app.source.clone(), version.clone()));
                            }
                        }
                    }
                },
            );
        }

        fn validate_local_server(
            validation: &mut ValidationBuilder,
            local_server: &app_raw::LocalServer,
            source: &Path,
        ) {
            fn validate_port(
                validation: &mut ValidationBuilder,
                value: Option<u16>,
                manifest_field_name: &str,
                cli_flag_name: &str,
                source: &Path,
            ) {
                if value == Some(0) {
                    validation.add_error(format!(
                        "{} in {} must be nonzero. Port 0 is only allowed when passed directly as {} to {}.",
                        manifest_field_name.log_color_highlight(),
                        source.display().to_string().log_color_highlight(),
                        format!("{cli_flag_name} 0").log_color_highlight(),
                        "golem server run".log_color_highlight(),
                    ));
                }
            }

            if let Some(router_addr) = local_server.router_addr.as_ref()
                && router_addr.parse::<std::net::Ipv4Addr>().is_err()
            {
                validation.add_error(format!(
                    "{} in {} must be an IPv4 address (e.g. {} or {}), but was {}.",
                    "localServer.routerAddr".log_color_highlight(),
                    source.display().to_string().log_color_highlight(),
                    "0.0.0.0".log_color_highlight(),
                    "127.0.0.1".log_color_highlight(),
                    router_addr.log_color_highlight(),
                ));
            }

            validate_port(
                validation,
                local_server.router_port,
                "localServer.routerPort",
                "--router-port",
                source,
            );
            validate_port(
                validation,
                local_server.custom_request_port,
                "localServer.customRequestPort",
                "--custom-request-port",
                source,
            );
            validate_port(
                validation,
                local_server.mcp_port,
                "localServer.mcpPort",
                "--mcp-port",
                source,
            );
        }

        fn add_component_template(
            &mut self,
            validation: &mut ValidationBuilder,
            source: &Path,
            template_name: String,
            template: app_raw::ComponentTemplate,
        ) {
            validation.with_context(
                vec![("template", template_name.to_string())],
                |validation| {
                    if let Some(err) = self
                        .component_layer_store
                        .add_layer(ComponentLayer {
                            id: ComponentLayerId::TemplateCommon(template_name.clone()),
                            parents: ComponentLayerId::parent_ids_from_raw_template_references(
                                template.templates.clone(),
                            ),
                            source: source.to_path_buf(),
                            properties: ComponentLayerPropertiesKind::Common(Box::new(
                                template.component_layer_properties().into(),
                            )),
                        })
                        .err()
                    {
                        validation.add_error(err.to_string())
                    }

                    self.record_selectable_presets(template.presets.keys());
                    let presets = PartitionedComponentPresets::new(template.presets);

                    if let Some(err) = self
                        .component_layer_store
                        .add_layer(ComponentLayer {
                            id: ComponentLayerId::TemplateEnvironmentPresets(template_name.clone()),
                            parents: vec![ComponentLayerId::TemplateCommon(template_name.clone())],
                            source: source.to_path_buf(),
                            properties: {
                                if presets.env_presets.is_empty() {
                                    ComponentLayerPropertiesKind::Empty
                                } else {
                                    ComponentLayerPropertiesKind::Presets {
                                        presets: presets.env_presets,
                                        default_preset: "".to_string(),
                                    }
                                }
                            },
                        })
                        .err()
                    {
                        validation.add_error(err.to_string())
                    }

                    if let Some(err) = self
                        .component_layer_store
                        .add_layer(ComponentLayer {
                            id: ComponentLayerId::TemplateCustomPresets(template_name.clone()),
                            parents: vec![ComponentLayerId::TemplateEnvironmentPresets(
                                template_name.clone(),
                            )],
                            source: source.to_path_buf(),
                            properties: {
                                match presets.default_custom_preset {
                                    Some(default_custom_preset) => {
                                        ComponentLayerPropertiesKind::Presets {
                                            presets: presets.custom_presets,
                                            default_preset: default_custom_preset,
                                        }
                                    }
                                    None => ComponentLayerPropertiesKind::Empty,
                                }
                            },
                        })
                        .err()
                    {
                        validation.add_error(err.to_string())
                    }
                },
            );
        }

        fn add_component(
            &mut self,
            validation: &mut ValidationBuilder,
            source: &Path,
            component_name: ComponentName,
            component: app_raw::Component,
        ) {
            validation.with_context(
                vec![("component", component_name.0.clone())],
                |validation| {
                    if let Some(err) = self
                        .component_layer_store
                        .add_layer(ComponentLayer {
                            id: ComponentLayerId::ComponentCommon(component_name.clone()),
                            parents: ComponentLayerId::parent_ids_from_raw_template_references(
                                component.templates.clone(),
                            ),
                            source: source.to_path_buf(),
                            properties: ComponentLayerPropertiesKind::Common(Box::new(
                                component.component_layer_properties().into(),
                            )),
                        })
                        .err()
                    {
                        validation.add_error(err.to_string())
                    }

                    self.record_selectable_presets(component.presets.keys());
                    let presets = PartitionedComponentPresets::new(component.presets);

                    if let Some(err) = self
                        .component_layer_store
                        .add_layer(ComponentLayer {
                            id: ComponentLayerId::ComponentEnvironmentPresets(
                                component_name.clone(),
                            ),
                            parents: vec![ComponentLayerId::ComponentCommon(
                                component_name.clone(),
                            )],
                            source: source.to_path_buf(),
                            properties: {
                                if presets.env_presets.is_empty() {
                                    ComponentLayerPropertiesKind::Empty
                                } else {
                                    ComponentLayerPropertiesKind::Presets {
                                        presets: presets.env_presets,
                                        default_preset: "".to_string(),
                                    }
                                }
                            },
                        })
                        .err()
                    {
                        validation.add_error(err.to_string())
                    }

                    if let Some(err) = self
                        .component_layer_store
                        .add_layer(ComponentLayer {
                            id: ComponentLayerId::ComponentCustomPresets(component_name.clone()),
                            parents: vec![ComponentLayerId::ComponentEnvironmentPresets(
                                component_name.clone(),
                            )],
                            source: source.to_path_buf(),
                            properties: {
                                match presets.default_custom_preset {
                                    Some(default_custom_preset) => {
                                        ComponentLayerPropertiesKind::Presets {
                                            presets: presets.custom_presets,
                                            default_preset: default_custom_preset,
                                        }
                                    }
                                    None => ComponentLayerPropertiesKind::Empty,
                                }
                            },
                        })
                        .err()
                    {
                        validation.add_error(err.to_string())
                    }
                },
            );
        }

        fn validate_unique_sources(&mut self, validation: &mut ValidationBuilder) {
            let entity_sources = std::mem::take(&mut self.entity_sources);
            entity_sources
                .into_iter()
                .filter(|(_, sources)| sources.len() > 1)
                .for_each(|(key, sources)| {
                    if let UniqueSourceCheckedEntityKey::Tool(tool_name) = &key {
                        add_tool_issues(
                            validation,
                            [ToolValidationIssue::error(
                                ToolValidationPhase::DeclarationDiscoveryIdentity,
                                ToolValidationCode::DuplicateDeclaration,
                                ToolEntityPath::tool(tool_name, "tools"),
                                sources.first().cloned(),
                                format!(
                                    "Tool declaration is defined in multiple sources: {}",
                                    sources.iter().map(|s| s.display()).join(", ")
                                ),
                            )],
                        );
                    } else {
                        validation.add_error(format!(
                            "{} {} is defined in multiple sources: {}",
                            key.entity_kind(),
                            key.entity_name(),
                            sources
                                .into_iter()
                                .map(|s| s.log_color_highlight())
                                .join(", ")
                        ));
                    }
                })
        }

        fn validate_tool_release_configuration(&mut self, validation: &mut ValidationBuilder) {
            let mut issues = Vec::new();
            for (environment_name, environment) in &self.environments {
                for name in super::unknown_default_tool_names(
                    environment
                        .tools
                        .as_ref()
                        .and_then(|tools| tools.defaults.as_ref()),
                    DEFAULT_TOOLS,
                ) {
                    validation.add_error(format!(
                        "Environment {environment_name} selects '{name}' in tools.defaults, which is not a default tool. The default tools are: {}",
                        DEFAULT_TOOLS
                            .iter()
                            .map(|tool| tool.name)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
            for (name, declaration) in &self.tool_middleware_declarations {
                if let Some(component_name) = &declaration.value.component
                    && !self.components.contains_key(component_name)
                {
                    validation.add_error(format!(
                        "Local tool middleware declaration {name} references unknown component {component_name}"
                    ));
                }
                if let Some(release) = &declaration.value.release
                    && let Err(error) = release.to_release_reference()
                {
                    validation.add_error(format!(
                        "Invalid release reference for tool middleware {name}: {error}"
                    ));
                }
            }

            for (environment_name, environment) in &self.environments {
                let Some(tools) = &environment.tools else {
                    continue;
                };
                for installation in &tools.middleware {
                    match installation.clone().into_common() {
                        Ok(installation) if !self.tool_middleware_declarations.contains_key(&installation.name) => validation.add_error(format!(
                            "Environment {environment_name} references undeclared tool middleware {}",
                            installation.name
                        )),
                        Err(error) => validation.add_error(format!("Invalid tool middleware installation in environment {environment_name}: {error}")),
                        _ => {}
                    }
                }
            }

            for (environment_name, releases) in &self.tool_middleware_releases {
                for published_name in releases.value.keys() {
                    match ToolMiddlewareName::try_from(published_name.as_str()) {
                        Err(error) => validation.add_error(error),
                        Ok(name) => match self.tool_middleware_declarations.get(&name) {
                            None => validation.add_error(format!("Environment {environment_name} publishes undeclared tool middleware {name}")),
                            Some(declaration) if declaration.value.release.is_some() => validation.add_error(format!("Environment {environment_name} cannot publish remote tool middleware {name}")),
                            _ => {}
                        }
                    }
                }
            }
            for (tool_name, declaration) in &self.tool_declarations {
                if declaration.value.tool.is_some() && declaration.value.component.is_none() {
                    validation.add_error(format!(
                        "Tool {tool_name} specifies `tool` without `component`"
                    ));
                }
                if declaration.value.component.is_some() && declaration.value.release.is_some() {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::LocalResolution,
                        ToolValidationCode::InvalidProvision,
                        ToolEntityPath::tool(tool_name, "tools.component"),
                        Some(declaration.source.clone()),
                        "Registry tool cannot specify `component` or inherit component-scoped provision",
                    ));
                }

                if let Some(component_name) = &declaration.value.component
                    && !self.components.contains_key(component_name)
                {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::DeclarationDiscoveryIdentity,
                        ToolValidationCode::MissingImplementation,
                        ToolEntityPath::tool(tool_name, "tools.component"),
                        Some(declaration.source.clone()),
                        format!(
                            "Local tool declaration references unknown component {component_name}"
                        ),
                    ));
                }

                if let Some(release) = &declaration.value.release
                    && let Err(error) = release.to_release_reference()
                {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::DeclarationDiscoveryIdentity,
                        ToolValidationCode::InvalidDeclaration,
                        ToolEntityPath::tool(tool_name, "tools.release"),
                        Some(declaration.source.clone()),
                        format!("Invalid release reference: {error}"),
                    ));
                }
            }

            for (component_name, component) in &mut self.components {
                for dependency in &mut component.value.0.dependencies {
                    let ComponentDependency::Tool { source, tool_name } = dependency else {
                        continue;
                    };

                    if !matches!(source, SubjectSource::RemoteRelease) {
                        continue;
                    }

                    match self.tool_declarations.get(tool_name) {
                        None => *source = SubjectSource::EnvironmentTool,
                        Some(declaration) if declaration.value.release.is_none() => {
                            if let Some(dependency_component) = &declaration.value.component {
                                if dependency_component == component_name {
                                    issues.push(ToolValidationIssue::error(
                                        ToolValidationPhase::BindingReferences,
                                        ToolValidationCode::InvalidDeclaration,
                                        ToolEntityPath::tool(
                                            tool_name,
                                            "components.dependencies.tools",
                                        ),
                                        Some(component.source.clone()),
                                        format!(
                                            "Component {component_name} cannot depend on its own guest bridge SDK"
                                        ),
                                    ));
                                }
                                *source = SubjectSource::Local {
                                    component_name: dependency_component.clone(),
                                };
                            } else {
                                issues.push(ToolValidationIssue::error(
                                    ToolValidationPhase::BindingReferences,
                                    ToolValidationCode::InvalidDeclaration,
                                    ToolEntityPath::tool(
                                        &*tool_name,
                                        "components.dependencies.tools",
                                    ),
                                    Some(component.source.clone()),
                                    format!(
                                        "Component {component_name} uses a name-only dependency for an implicit local tool; set tools.{tool_name}.component or use component/name to identify its build dependency"
                                    ),
                                ));
                            }
                        }
                        Some(_) => {}
                    }
                }
            }

            for (environment_name, releases) in &self.tool_releases {
                for published_name in releases.value.keys() {
                    let Ok(tool_name) = ToolName::try_from(published_name.as_str()) else {
                        issues.push(ToolValidationIssue::error(
                            ToolValidationPhase::DeclarationDiscoveryIdentity,
                            ToolValidationCode::InvalidName,
                            ToolEntityPath::tool(published_name, "toolReleases"),
                            Some(releases.source.clone()),
                            format!("Environment {environment_name} publishes invalid tool name"),
                        ));
                        continue;
                    };
                    match self.tool_declarations.get(&tool_name) {
                        None => issues.push(ToolValidationIssue::error(
                            ToolValidationPhase::BindingReferences,
                            ToolValidationCode::MissingDeclaration,
                            ToolEntityPath::tool(&tool_name, "toolReleases"),
                            Some(releases.source.clone()),
                            format!("Environment {environment_name} publishes undeclared tool"),
                        )),
                        Some(declaration) if declaration.value.release.is_some() => {
                            issues.push(ToolValidationIssue::error(
                                ToolValidationPhase::DeclarationDiscoveryIdentity,
                                ToolValidationCode::InvalidDeclaration,
                                ToolEntityPath::tool(&tool_name, "toolReleases"),
                                Some(releases.source.clone()),
                                format!(
                                    "Environment {environment_name} cannot publish remote tool"
                                ),
                            ));
                        }
                        Some(_) => {}
                    }
                }
            }
            add_tool_issues(validation, issues);
        }

        /// Records preset names (from a component, template, agent, or tool) that an
        /// environment can select into [`Self::custom_preset_names`]. Env-scoped
        /// `app-env:` presets are applied automatically rather than selected by
        /// name, so they are excluded.
        fn record_selectable_presets<'a>(&mut self, names: impl Iterator<Item = &'a String>) {
            for name in names {
                if !name.starts_with(APP_ENV_PRESET_PREFIX) {
                    self.custom_preset_names.insert(name.clone());
                }
            }
        }

        /// Validates that every preset an environment declares is defined somewhere.
        /// Preset selection (see `ComponentLayer::apply`) silently drops names it
        /// does not recognise, so without this an environment typo would apply no
        /// preset with no warning. The `--preset` flag is checked separately, in
        /// [`Self::validate_selected_preset_references`].
        fn validate_environment_preset_references(&self, validation: &mut ValidationBuilder) {
            for (environment_name, environment) in &self.environments {
                let referenced = environment.component_presets.clone().into_vec();
                if referenced.is_empty() {
                    continue;
                }
                validation.with_context(
                    vec![("environment", environment_name.0.clone())],
                    |validation| {
                        for preset in referenced {
                            self.validate_preset_defined(validation, &preset, None);
                        }
                    },
                );
            }
        }

        /// Validates the presets actually selected for this run. Environment presets
        /// are covered by [`Self::validate_environment_preset_references`]; this also
        /// catches presets given with `--preset`, which replace the environment's
        /// list and would otherwise be silently dropped.
        fn validate_selected_preset_references(
            &self,
            validation: &mut ValidationBuilder,
            selector: &ComponentPresetSelector,
        ) {
            let environment_refs = self
                .environments
                .get(&selector.environment)
                .map(|environment| environment.component_presets.clone().into_set())
                .unwrap_or_default();

            for preset in &selector.presets {
                // Skip presets that came from the environment; those are already
                // reported by validate_environment_preset_references.
                if environment_refs.contains(&preset.0) {
                    continue;
                }
                self.validate_preset_defined(validation, &preset.0, Some("--preset"));
            }
        }

        /// Adds an error if `preset` is not a defined selectable preset name.
        /// `selected_with` names the flag it came from, when not an environment.
        fn validate_preset_defined(
            &self,
            validation: &mut ValidationBuilder,
            preset: &str,
            selected_with: Option<&str>,
        ) {
            if self.custom_preset_names.contains(preset) {
                return;
            }
            let source = selected_with
                .map(|flag| format!(" selected with {flag}"))
                .unwrap_or_default();
            validation.add_error(format!(
                "Unknown preset {}{source}.\n{}",
                preset.log_color_error_highlight(),
                self.available_options_help(
                    "presets",
                    "preset names",
                    preset,
                    self.custom_preset_names.iter().map(String::as_str),
                ),
            ));
        }

        fn resolve_and_validate_components(
            &mut self,
            validation: &mut ValidationBuilder,
            component_presets: &ComponentPresetSelector,
            application_name: &ApplicationName,
        ) {
            for (component_name, (source, dir)) in self.component_names_to_source_and_dir.clone() {
                validation.with_context(
                    vec![
                        ("source", source.to_string_lossy().to_string()),
                        ("component", component_name.to_string()),
                    ],
                    |validation| {
                        self.resolve_and_validate_component(
                            validation,
                            component_presets,
                            application_name,
                            source,
                            dir,
                            component_name,
                        );
                    },
                );
            }
        }

        fn resolve_and_validate_component(
            &mut self,
            validation: &mut ValidationBuilder,
            component_presets: &ComponentPresetSelector,
            application_name: &ApplicationName,
            source: PathBuf,
            dir: Option<PathBuf>,
            component_name: ComponentName,
        ) {
            let component_dir = match fs::parent_or_err(&source)
                .and_then(fs::absolute_lexical_path)
                .map(|path| {
                    let path = dir.as_ref().map(|dir| path.join(dir)).unwrap_or(path);
                    fs::normalize_path_lexically(&path)
                }) {
                Ok(path) => path,
                Err(err) => {
                    validation.add_error(err.to_string());
                    return;
                }
            };

            let component_dir_str =
                match fs::path_to_str(&component_dir).map(|path| path.to_string()) {
                    Ok(path) => path,
                    Err(err) => {
                        validation.add_error(err.to_string());
                        return;
                    }
                };

            let development_root = self.development_roots.get(&source);
            let build_root = match development_root
                .map(|(root, _)| fs::path_to_str(root))
                .transpose()
            {
                Ok(root) => root.unwrap_or(&self.app_root_dir_str),
                Err(err) => {
                    validation.add_error(err.to_string());
                    return;
                }
            };
            let mut ctx = ComponentLayerApplyContext::new(
                Some(application_name),
                Some(component_name.clone()),
                Some(self.app_root_dir_str.clone()),
                Some(self.golem_temp_dir_str.clone()),
                Some(component_dir_str.clone()),
                Some(if self.cargo_workspace_mode && development_root.is_none() {
                    self.app_root_dir_str.clone()
                } else {
                    component_dir_str.clone()
                }),
            );
            ctx.component_build_root_dir = Some(build_root.to_owned());
            if let Some((_, producer_name)) = development_root {
                let producer_application =
                    ApplicationName(producer_name.clone().unwrap_or_else(|| {
                        component_name
                            .0
                            .split(':')
                            .next()
                            .unwrap_or(&component_name.0)
                            .to_owned()
                    }));
                let build_ctx = ComponentLayerApplyContext::new(
                    Some(&producer_application),
                    Some(component_name.clone()),
                    Some(build_root.to_owned()),
                    None,
                    Some(component_dir_str.clone()),
                    None,
                );
                ctx.moonbit_build_package_path = build_ctx.moonbit_build_package_path;
                ctx.moonbit_producer_name = producer_name.clone();
            }

            match self.component_layer_store.value(
                &ComponentLayerId::ComponentCustomPresets(component_name.clone()),
                component_presets,
                &ctx,
            ) {
                Ok(mut component_layer_properties) => {
                    component_layer_properties
                        .properties
                        .tool_bindings
                        .initialize(self.default_tools.iter().map(ToString::to_string).collect());
                    if component_layer_properties
                        .properties
                        .node_http_routers
                        .value()
                        .is_some()
                        && *component_layer_properties.properties.guest_language.value()
                            != Some(GuestLanguage::TypeScript)
                    {
                        validation.add_error(format!(
                            "Component {component_name}: nodeHttpRouters requires TypeScript. Set guestLanguage: ts on the component template or remove nodeHttpRouters."
                        ));
                    }
                    let node_http_routers =
                        component_layer_properties.validated_node_http_routers(validation);
                    let component_properties = ComponentProperties::from_merged(
                        validation,
                        dir,
                        component_dir,
                        &component_layer_properties,
                        node_http_routers,
                    );
                    Self::validate_unique_file_targets(validation, &component_properties);
                    self.validate_component_dependencies(
                        validation,
                        &component_name,
                        &component_properties.dependencies,
                    );
                    self.components.insert(
                        component_name,
                        WithSource::new(source, (component_properties, component_layer_properties)),
                    );
                }
                Err(StoreGetValueError::MultipleParentPaths {
                    layer,
                    first_path,
                    second_path,
                }) => validation.add_error(multiple_template_paths_error(
                    component_name.as_str(),
                    &layer,
                    &first_path,
                    &second_path,
                )),
                Err(err) => validation.add_error(format!("Failed to resolve component: {err}")),
            }
        }

        // Manifest-time check for duplicate IFS target paths. This catches obvious
        // collisions between literal file entries early (before deploy). Directory sources
        // are only expanded at build time, so `ifs::validate_unique_targets` remains the
        // backstop for collisions that only appear after expansion.
        fn validate_unique_file_targets(
            validation: &mut ValidationBuilder,
            component_properties: &ComponentProperties,
        ) {
            let duplicate_targets = component_properties
                .files
                .iter()
                .map(|file| &file.target.path)
                .counts()
                .into_iter()
                .filter(|&(_, count)| count > 1)
                .map(|(path, _)| path.to_string())
                .collect::<Vec<_>>();

            if !duplicate_targets.is_empty() {
                validation.add_error(format!(
                    "Multiple initial component files map to the same target path: {}",
                    duplicate_targets.into_iter().join(", ")
                ));
            }
        }

        fn validate_component_dependencies(
            &self,
            validation: &mut ValidationBuilder,
            component_name: &ComponentName,
            dependencies: &[ComponentDependency],
        ) {
            for dependency in dependencies {
                let Some(dependency_component_name) = dependency.component_name() else {
                    continue;
                };
                if dependency_component_name == component_name {
                    validation.add_error(format!(
                        "Component {} cannot depend on its own guest bridge SDK",
                        component_name.as_str().log_color_highlight(),
                    ));
                }
                if !self
                    .component_names_to_source_and_dir
                    .contains_key(dependency_component_name)
                {
                    validation.add_error(format!(
                        "Component {} depends on unknown component {}",
                        component_name.as_str().log_color_highlight(),
                        dependency_component_name
                            .as_str()
                            .log_color_error_highlight(),
                    ));
                }
            }
        }

        fn validate_http_api_deployments(
            &self,
            validation: &mut ValidationBuilder,
            environments: &BTreeMap<EnvironmentName, app_raw::Environment>,
        ) {
            for (environment, api_deployments) in &self.http_api_deployments {
                if !environments.contains_key(environment) {
                    validation.add_warn(format!(
                        "Unknown environment in manifest: {}\n\n{}",
                        environment.0.log_color_highlight(),
                        self.available_profiles(
                            environments.keys().map(|p| p.0.as_str()),
                            &environment.0
                        )
                    ));
                }

                let mut agent_domains = BTreeMap::<_, Vec<_>>::new();
                for (domain, api_deployment) in api_deployments {
                    for agent in api_deployment.value.agents.keys() {
                        agent_domains.entry(agent).or_default().push(domain);
                    }
                }
                for (agent, domains) in agent_domains {
                    if domains.len() > 1 {
                        validation.add_error(format!(
                            "Agent type {} is deployed to multiple HTTP API domains in environment {}: {}. An agent type can only be deployed to one domain per environment, because its webhook URL uses a single domain. List the agent type under one domain only; one domain can serve many agent types. To serve the same functionality on another domain, define a separate agent type for that domain that calls this agent.",
                            agent.0.log_color_highlight(),
                            environment.0.log_color_highlight(),
                            domains
                                .iter()
                                .map(|domain| domain.0.log_color_highlight().to_string())
                                .join(", "),
                        ));
                    }
                }
            }
        }

        fn validate_deployment_domain_kinds(&self, validation: &mut ValidationBuilder) {
            for (environment, api_deployments) in &self.http_api_deployments {
                let Some(mcp_deployments) = self.mcp_deployments.get(environment) else {
                    continue;
                };
                for domain in api_deployments.keys() {
                    if mcp_deployments.contains_key(domain) {
                        validation.add_error(format!(
                            "Domain {} in environment {} has both an HTTP API deployment and an MCP deployment. A domain may hold an HTTP API deployment or an MCP deployment, not both.",
                            domain.0.log_color_highlight(),
                            environment.0.log_color_highlight(),
                        ));
                    }
                }
            }
        }

        fn validate_mcp_imports(
            &self,
            validation: &mut ValidationBuilder,
            environments: &BTreeMap<EnvironmentName, app_raw::Environment>,
        ) {
            for (environment, imports) in &self.mcp_imports {
                let mut names = BTreeSet::new();
                for import in &imports.value {
                    if let Some(name) = &import.name
                        && !names.insert(name)
                    {
                        validation.add_error(format!(
                            "Duplicate MCP import name '{name}' in environment '{environment}'; use distinct names"
                        ));
                    }
                }
                if !environments.contains_key(environment) {
                    validation.add_warn(format!(
                        "Unknown environment in manifest: {}\n\n{}",
                        environment.0.log_color_highlight(),
                        self.available_profiles(
                            environments.keys().map(|p| p.0.as_str()),
                            &environment.0
                        )
                    ));
                }
            }
        }

        fn available_profiles<'a, I: IntoIterator<Item = &'a str>>(
            &self,
            available_profiles: I,
            unknown: &str,
        ) -> String {
            self.available_options_help("profiles", "profile names", unknown, available_profiles)
        }

        fn available_options_help<'a, I: IntoIterator<Item = &'a str>>(
            &self,
            entity_plural: &str,
            entity_name_plural: &str,
            unknown_option: &str,
            name_options: I,
        ) -> String {
            let options = name_options.into_iter().collect::<Vec<_>>();
            if options.is_empty() {
                return format!("No {entity_plural} are defined");
            }

            let fuzzy_search = FuzzySearch::new(options.iter().copied());

            let hint = match fuzzy_search.find(unknown_option) {
                Err(fuzzy::Error::Ambiguous {
                    highlighted_options,
                    ..
                }) => {
                    if highlighted_options.len() == 1 {
                        format!(
                            "Did you mean {}?\n\n",
                            highlighted_options[0].log_color_highlight()
                        )
                    } else {
                        format!(
                            "Did you mean one of {}?\n\n",
                            highlighted_options
                                .iter()
                                .map(|option| option.bold())
                                .join(",")
                        )
                    }
                }
                _ => "".to_string(),
            };

            format!(
                "{}{}\n{}",
                hint,
                format!("Available {entity_name_plural}:").log_color_help_group(),
                options.iter().map(|name| format!("- {name}")).join("\n")
            )
        }
    }

    /// Merges a further HTTP API deployment entry for an already defined domain of the
    /// environment. Domain-level options must agree; an agent type listed in both
    /// entries must have the same options.
    fn merge_http_api_deployment(
        validation: &mut ValidationBuilder,
        environment: &EnvironmentName,
        domain: &Domain,
        existing: &mut WithSource<HttpApiDeploymentDeployProperties>,
        source: &Path,
        properties: HttpApiDeploymentDeployProperties,
    ) {
        if existing.value.scheme != properties.scheme
            || existing.value.webhooks_prefix != properties.webhooks_prefix
            || existing.value.openapi_prefix != properties.openapi_prefix
        {
            validation.add_error(format!(
                "HTTP API deployment {} in environment {} is defined in {} and {} with different scheme, webhookUrl or openapiEndpoint",
                domain.0.log_color_highlight(),
                environment.0.log_color_highlight(),
                existing.source.display(),
                source.display(),
            ));
            return;
        }
        for (agent, options) in properties.agents {
            match existing.value.agents.entry(agent) {
                btree_map::Entry::Vacant(entry) => {
                    entry.insert(options);
                }
                btree_map::Entry::Occupied(entry) => {
                    if entry.get() != &options {
                        validation.add_error(format!(
                            "Agent type {} in HTTP API deployment {} in environment {} has different options in {} and {}",
                            entry.key().0.log_color_highlight(),
                            domain.0.log_color_highlight(),
                            environment.0.log_color_highlight(),
                            existing.source.display(),
                            source.display(),
                        ));
                    }
                }
            }
        }
    }

    /// Merges a further MCP deployment entry for an already defined domain of the
    /// environment. An agent type or tool listed in both entries must have the same
    /// options.
    fn merge_mcp_deployment(
        validation: &mut ValidationBuilder,
        environment: &EnvironmentName,
        domain: &Domain,
        existing: &mut WithSource<McpDeploymentDeployProperties>,
        source: &Path,
        properties: McpDeploymentDeployProperties,
    ) {
        for (agent, options) in properties.agents {
            match existing.value.agents.entry(agent) {
                btree_map::Entry::Vacant(entry) => {
                    entry.insert(options);
                }
                btree_map::Entry::Occupied(entry) => {
                    if entry.get() != &options {
                        validation.add_error(format!(
                            "Agent type {} in MCP deployment {} in environment {} has different options in {} and {}",
                            entry.key().0.log_color_highlight(),
                            domain.0.log_color_highlight(),
                            environment.0.log_color_highlight(),
                            existing.source.display(),
                            source.display(),
                        ));
                    }
                }
            }
        }
        for (tool, options) in properties.tools {
            match existing.value.tools.entry(tool) {
                btree_map::Entry::Vacant(entry) => {
                    entry.insert(options);
                }
                btree_map::Entry::Occupied(entry) => {
                    if entry.get() != &options {
                        validation.add_error(format!(
                            "Tool {} in MCP deployment {} in environment {} has different options in {} and {}",
                            entry.key().as_str().log_color_highlight(),
                            domain.0.log_color_highlight(),
                            environment.0.log_color_highlight(),
                            existing.source.display(),
                            source.display(),
                        ));
                    }
                }
            }
        }
    }

    #[allow(unused)]
    fn check_not_empty(
        validation: &mut ValidationBuilder,
        property_name: &str,
        value: &str,
    ) -> bool {
        let is_empty = value.is_empty();
        if is_empty {
            validation.add_error(format!(
                "Property {} is empty",
                property_name.log_color_highlight()
            ));
        }
        !is_empty
    }

    fn resolve_agent_security(
        validation: &mut ValidationBuilder,
        agent_options: &app_raw::HttpApiDeploymentAgentOptions,
    ) -> Option<HttpApiDeploymentAgentSecurity> {
        match (
            &agent_options.security_scheme,
            &agent_options.test_session_header_name,
        ) {
            (Some(_), Some(_)) => {
                validation.add_error(
                    "Only one of securityScheme and testSessionHeaderName may be provided".into(),
                );
                None
            }
            (Some(security_scheme), None) => Some(HttpApiDeploymentAgentSecurity::SecurityScheme(
                SecuritySchemeAgentSecurity {
                    security_scheme: security_scheme.clone(),
                },
            )),
            (None, Some(test_session_header_name)) => Some(
                HttpApiDeploymentAgentSecurity::TestSessionHeader(TestSessionHeaderAgentSecurity {
                    header_name: test_session_header_name.clone(),
                }),
            ),
            (None, None) => None,
        }
    }
}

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
mod test {
    use crate::bridge_gen::{BridgeMode, bridge_client_directory_name};
    use crate::fs;
    use crate::model::app::{
        AgentLayerId, Application, ApplicationPreload, ComponentDependency,
        ComponentLayerApplyContext, ComponentLayerId, ComponentPresetSelector,
        EnvironmentToolBridgeRequests, SubjectSource, ToolName, includes_from_yaml_file,
    };
    use crate::model::app_raw;
    use crate::model::cascade::property::Property;
    use crate::model::cascade::property::optional::OptionalPropertyTraceElem;
    use crate::model::config::resolver::ConfigSourcePlan;
    use crate::model::language::GuestLanguage;
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::application::ApplicationName;
    use golem_common::model::component::ComponentName;
    use golem_common::model::domain_registration::Domain;
    use golem_common::model::environment::EnvironmentName;
    use golem_common::model::http_api_deployment::HttpApiDeploymentScheme;
    use golem_common::model::tool::ToolFilesystemAccess;
    use golem_common::schema::config::{
        ConfigFieldKind, ConfigFieldSchema, ConfigOrigin, ConfigSchema,
    };
    use golem_common::schema::{NamedFieldType, SchemaGraph, SchemaType, SchemaValue};
    use indexmap::IndexMap;
    use indoc::indoc;
    use itertools::Itertools;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use tempfile::TempDir;
    use test_r::test;

    #[test]
    fn config_catalog_resolves_installed_package_defaults_and_local_overrides() {
        let source = indoc! { r#"
            app: catalog-app
            environments:
              local: { server: local }
            componentTemplates:
              agent-settings:
                config:
                  settings: { templated: template }
            components:
              app:main:
                componentWasm: main.wasm
                config:
                  settings: { componentOnly: component, packageOnly: component }
            agents:
              test-agent:
                package: utilities
                templates: agent-settings
                config:
                  settings: { localOnly: local }
        "# };
        let (mut app, tmp) = load_app_for_env(source, "local", &[]);
        let package_source = tmp.path().join("package-manifest.json");
        app.package_agent_defaults.insert(
            parse_agent_type_name("test-agent"),
            super::WithSource::new(
                package_source.clone(),
                super::PackageAgentDefaults {
                    agent: serde_json::from_value(json!({
                        "config": {"settings": {
                            "packageOnly": "package",
                            "required": "package-required",
                            "templated": "package"
                        }}
                    }))
                    .unwrap(),
                    origin: golem_common::model::component_metadata::ConfigPackageOrigin {
                        source: "utilities.golem".into(),
                        package_digest: "sha256:package-content".into(),
                    },
                },
            ),
        );
        let schema = ConfigSchema {
            graph: SchemaGraph::empty(),
            descriptors: BTreeMap::new(),
            fields: vec![ConfigFieldSchema {
                path: vec!["settings".into()],
                kind: ConfigFieldKind::Static,
                value_type: SchemaType::record(
                    [
                        "componentOnly",
                        "packageOnly",
                        "required",
                        "templated",
                        "localOnly",
                    ]
                    .into_iter()
                    .map(|name| NamedFieldType {
                        name: name.into(),
                        body: SchemaType::string(),
                        metadata: Default::default(),
                    })
                    .collect(),
                ),
                default: None,
            }],
        };
        let code = ConfigOrigin {
            file: "metadata.wasm".into(),
            path: vec![],
            layer: "code".into(),
            package: None,
        };
        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            let plan = app
                .resolve_config(&schema, agent.config_layers(), &code)
                .unwrap();
            assert_eq!(
                plan[0].source,
                ConfigSourcePlan::Static(SchemaValue::Record {
                    fields: [
                        "component",
                        "package",
                        "package-required",
                        "template",
                        "local"
                    ]
                    .into_iter()
                    .map(|value| SchemaValue::String(value.into()))
                    .collect()
                })
            );
            for field in ["packageOnly", "required"] {
                let origin = &plan[0].origins[&vec!["settings".into(), field.into()]];
                assert_eq!(origin.file, package_source);
                assert_eq!(origin.layer, "agent:test-agent:package");
                assert_eq!(origin.package.as_ref().unwrap().source, "utilities.golem");
                assert_eq!(
                    origin.package.as_ref().unwrap().package_digest,
                    "sha256:package-content"
                );
                assert_eq!(
                    agent.config_source_at(&["settings".into(), field.into()]),
                    Some(package_source.as_path())
                );
                assert_eq!(
                    origin.path,
                    vec!["agents", "test-agent", "config", "settings", field]
                );
            }
            for field in ["componentOnly", "templated", "localOnly"] {
                assert_eq!(
                    agent.config_source_at(&["settings".into(), field.into()]),
                    Some(tmp.path().join("golem.yaml").as_path())
                );
            }
            let origin = |field: &str| &plan[0].origins[&vec!["settings".into(), field.into()]];
            assert_eq!(origin("componentOnly").layer, "component:app:main:common");
            assert!(origin("componentOnly").package.is_none());
            assert!(origin("templated").package.is_none());
            assert!(origin("localOnly").package.is_none());
            assert_eq!(
                origin("templated").path,
                vec![
                    "componentTemplates",
                    "agent-settings",
                    "config",
                    "settings",
                    "templated"
                ]
            );
            assert_eq!(origin("localOnly").layer, "agent:test-agent:common");
        });
        app.agents.remove(&parse_agent_type_name("test-agent"));
        assert!(app.agent_ids().any(|name| name.0 == "test-agent"));
        assert_eq!(
            app.agent_declaration_source(&parse_agent_type_name("test-agent")),
            Some(package_source.as_path())
        );
        let mut schema = schema;
        if let SchemaType::Record { fields, .. } = &mut schema.fields[0].value_type {
            fields.retain(|field| field.name != "localOnly");
        }
        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            let plan = app
                .resolve_config(&schema, agent.config_layers(), &code)
                .unwrap();
            assert_eq!(
                plan[0].source,
                ConfigSourcePlan::Static(SchemaValue::Record {
                    fields: ["component", "package", "package-required", "package"]
                        .into_iter()
                        .map(|value| SchemaValue::String(value.into()))
                        .collect(),
                })
            );
            assert_eq!(
                plan[0].origins[&vec!["settings".into(), "templated".into()]]
                    .package
                    .as_ref()
                    .unwrap()
                    .source,
                "utilities.golem"
            );
        });
    }

    #[test]
    fn config_catalog_resolves_retained_agent_and_tool_layers() {
        let source = indoc! { r#"
            app: catalog-app
            environments:
              local:
                server: local
            config:
              local:
                selected: CATALOG_BODY
                live: { $kind: shared }
            componentTemplates:
              base:
                config:
                  setting: { left: 1, right: 2 }
            components:
              app:main:
                templates: base
                componentWasm: main.wasm
            agents:
              test-agent:
                config:
                  setting: { $config: selected }
                presets:
                  app-env:local:
                    config: { integration: { $config: live } }
            tools:
              grep:
                config:
                  setting: { $config: selected }
        "# };
        let schema = ConfigSchema {
            graph: SchemaGraph::empty(),
            descriptors: BTreeMap::new(),
            fields: vec![
                ConfigFieldSchema {
                    path: vec!["setting".into()],
                    kind: ConfigFieldKind::Static,
                    value_type: SchemaType::record(vec![
                        NamedFieldType {
                            name: "left".into(),
                            body: SchemaType::u32(),
                            metadata: Default::default(),
                        },
                        NamedFieldType {
                            name: "right".into(),
                            body: SchemaType::u32(),
                            metadata: Default::default(),
                        },
                    ]),
                    default: None,
                },
                ConfigFieldSchema {
                    path: vec!["integration".into()],
                    kind: ConfigFieldKind::Shared,
                    value_type: SchemaType::option(SchemaType::string()),
                    default: None,
                },
                ConfigFieldSchema {
                    path: vec!["port".into()],
                    kind: ConfigFieldKind::Static,
                    value_type: SchemaType::u32(),
                    default: Some(SchemaValue::U32(4000)),
                },
            ],
        };
        for (body, valid) in [("{ left: 13, right: 29 }", true), ("{ left: 13 }", false)] {
            let (app, tmp) = load_app_for_env(&source.replace("CATALOG_BODY", body), "local", &[]);
            let code = ConfigOrigin {
                file: "metadata.wasm".into(),
                path: vec![],
                layer: "code".into(),
                package: None,
            };
            with_resolved_agent(&app, "app:main", "test-agent", |agent| {
                let result = app.resolve_config(&schema, agent.config_layers(), &code);
                assert_eq!(result.is_ok(), valid);
                if let Ok(plan) = result {
                    assert_eq!(
                        plan[0].source,
                        ConfigSourcePlan::Static(SchemaValue::Record {
                            fields: vec![SchemaValue::U32(13), SchemaValue::U32(29)]
                        })
                    );
                    assert_eq!(
                        plan[1].source,
                        ConfigSourcePlan::Shared {
                            catalog_path: vec!["live".into()]
                        }
                    );
                    assert_eq!(
                        plan[1].origins[&vec!["integration".into()]].path,
                        vec![
                            "agents",
                            "test-agent",
                            "presets",
                            "app-env:local",
                            "config",
                            "integration"
                        ]
                    );
                    assert_eq!(
                        plan[0].catalog_origin.as_ref().unwrap().file,
                        tmp.path().join("golem.yaml")
                    );
                    assert_eq!(
                        plan[2].source,
                        ConfigSourcePlan::Static(SchemaValue::U32(4000))
                    );
                    assert_eq!(plan[2].origins[&vec!["port".into()]].layer, "code");
                    let mut next_schema = schema.clone();
                    next_schema.fields[2].default = Some(SchemaValue::U32(5000));
                    let next = app
                        .resolve_config(&next_schema, agent.config_layers(), &code)
                        .unwrap();
                    assert_eq!(next[0].source, plan[0].source);
                    assert_eq!(
                        next[2].source,
                        ConfigSourcePlan::Static(SchemaValue::U32(5000))
                    );
                    assert_eq!(
                        plan[2].source,
                        ConfigSourcePlan::Static(SchemaValue::U32(4000))
                    );
                }
            });
            let tool = app
                .resolve_tool_provision(
                    &ToolName::try_from("grep").unwrap(),
                    &parse_component_name("app:main"),
                )
                .unwrap();
            let result = app.resolve_config(&schema, &tool.layer_properties.config_layers, &code);
            assert_eq!(result.is_ok(), valid);
            if let Ok(plan) = result {
                assert_eq!(plan[1].source, ConfigSourcePlan::SharedAbsence);
            }
        }
    }

    #[test]
    fn config_catalog_sources_preserve_files_and_reject_duplicate_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root_source = tmp.path().join("golem.yaml");
        let catalog_source = tmp.path().join("included.yaml");
        for duplicate in [false, true] {
            let mut root = indoc! {r#"
                app: catalog-app
                environments:
                  local: { server: local }
                components:
                  app:main:
                    componentWasm: main.wasm
                    config: { setting: { $config: values.port } }
            "#}
            .to_owned();
            if duplicate {
                root.push_str("\nconfig:\n  local:\n    values: { other: 19 }\n");
            }
            let apps = vec![
                app_raw::ApplicationWithSource::from_yaml_string(root_source.clone(), &root)
                    .unwrap(),
                app_raw::ApplicationWithSource::from_yaml_string(
                    catalog_source.clone(),
                    "config:\n  local:\n    values: { port: 8123 }\n",
                )
                .unwrap(),
            ];
            let preload = Application::preload_from_raw_apps(&apps)
                .into_product()
                .0
                .unwrap();
            let (app, _, errors) = Application::from_raw_apps(
                tmp.path().to_path_buf(),
                preload.application_name,
                preload.environments,
                preload.local_server,
                selector("local", &[]),
                apps,
            )
            .into_product();
            if duplicate {
                assert!(
                    errors
                        .iter()
                        .any(|error| error.contains("included.yaml:config.local.values")
                            && error.contains("golem.yaml:config.local.values")),
                    "{errors:?}"
                );
            } else {
                assert!(errors.is_empty(), "{errors:?}");
                let app = app.unwrap();
                let schema = ConfigSchema {
                    graph: SchemaGraph::empty(),
                    descriptors: BTreeMap::new(),
                    fields: vec![ConfigFieldSchema {
                        path: vec!["setting".into()],
                        kind: ConfigFieldKind::Static,
                        value_type: SchemaType::u32(),
                        default: None,
                    }],
                };
                let code = ConfigOrigin {
                    file: "metadata.wasm".into(),
                    path: vec![],
                    layer: "code".into(),
                    package: None,
                };
                let component_name = parse_component_name("app:main");
                let component = app.component(&component_name);
                let plan = app
                    .resolve_config(&schema, component.config_layers(), &code)
                    .unwrap();
                assert_eq!(
                    plan[0].source,
                    ConfigSourcePlan::Static(SchemaValue::U32(8123))
                );
                assert_eq!(
                    plan[0].origins[&vec!["setting".into()]].file,
                    catalog_source
                );
                assert_eq!(
                    plan[0].origins[&vec!["setting".into()]].path,
                    vec!["config", "local", "values", "port"]
                );
            }
        }
    }

    #[test]
    fn test_layer_non_matching_defaults() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug
              cloud:
                server: cloud
                componentPresets: release

            componentTemplates:
              malbogle:
                componentWasm: dummy-component.wasm

            components:
              # Defines debug/release so they are known preset names; app:main
              # below deliberately does not define them, to exercise the fallback.
              app:other:
                componentWasm: other.wasm
                presets:
                  debug:
                    componentWasm: other-debug.wasm
                  release:
                    componentWasm: other-release.wasm
              app:main:
                templates: malbogle
                presets:
                  a:
                    componentWasm: a.wasm
                  b:
                    componentWasm: b.wasm

        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);

        assert_eq!(component.wasm(), app_tmp_dir.path().join("a.wasm"));
    }

    #[test]
    fn test_component_resolution_order_is_common_env_custom() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              app:main:
                componentWasm: common.wasm
                env:
                  KEY: common
                  COMMON_ONLY: common
                presets:
                  app-env:local:
                    componentWasm: env.wasm
                    env:
                      KEY: env
                      ENV_ONLY: env
                  debug:
                    componentWasm: custom.wasm
                    env:
                      KEY: custom
                      CUSTOM_ONLY: custom
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);

        assert_eq!(component.wasm(), app_tmp_dir.path().join("custom.wasm"));
        assert_eq!(
            component.env().get("KEY").cloned(),
            Some("custom".to_string())
        );
        assert_eq!(
            component.env().get("COMMON_ONLY").cloned(),
            Some("common".to_string())
        );
        assert_eq!(
            component.env().get("ENV_ONLY").cloned(),
            Some("env".to_string())
        );
        assert_eq!(
            component.env().get("CUSTOM_ONLY").cloned(),
            Some("custom".to_string())
        );
        assert_eq!(
            component_applied_layers_trace(&component),
            vec![
                "app:main".to_string(),
                "app:main[app-env:local]".to_string(),
                "app:main[debug]".to_string(),
            ]
        );
    }

    #[test]
    fn node_http_routers_require_resolved_typescript_language() {
        for language in [
            None,
            Some("ts"),
            Some("rust"),
            Some("scala"),
            Some("moonbit"),
            Some("effect"),
        ] {
            for location in [
                "absent",
                "component",
                "template",
                "component-preset",
                "template-preset",
            ] {
                for routers in [json!({}), json!({"3000": {"name": "Web", "mount": "/"}})] {
                    let mut manifest = json!({
                        "app": "hello-app",
                        "environments": {"local": {"server": "local", "componentPresets": "selected"}},
                        "componentTemplates": {"base": {
                            "componentWasm": "main.wasm", "presets": {"selected": {}}
                        }},
                        "components": {"app:main": {"templates": "base", "presets": {"selected": {}}}}
                    });
                    if let Some(language) = language {
                        manifest["componentTemplates"]["base"]["guestLanguage"] = json!(language);
                    }
                    match location {
                        "component" => {
                            manifest["components"]["app:main"]["nodeHttpRouters"] = routers
                        }
                        "template" => {
                            manifest["componentTemplates"]["base"]["nodeHttpRouters"] = routers
                        }
                        "component-preset" => {
                            manifest["components"]["app:main"]["presets"]["selected"]["nodeHttpRouters"] =
                                routers
                        }
                        "template-preset" => {
                            manifest["componentTemplates"]["base"]["presets"]["selected"]["nodeHttpRouters"] =
                                routers
                        }
                        "absent" => (),
                        _ => unreachable!(),
                    }
                    let errors = load_app_errors(&serde_yaml::to_string(&manifest).unwrap());
                    if location == "absent" || language == Some("ts") {
                        assert!(errors.is_empty(), "{language:?}/{location}: {errors:#?}");
                    } else {
                        assert_eq!(errors.len(), 1, "{language:?}/{location}: {errors:#?}");
                        assert!(errors[0].contains("app:main"), "{errors:#?}");
                        assert!(
                            errors[0].contains("nodeHttpRouters requires TypeScript"),
                            "{errors:#?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn node_http_router_names_mounts_and_serialization() {
        let mut manifest = json!({
            "app": "hello-app",
            "environments": {"local": {"server": "local"}},
            "componentTemplates": {"base": {"guestLanguage": "ts"}},
            "components": {"app:main": {
                "templates": "base", "componentWasm": "main.wasm",
                "build": [{"command": "npx rollup -c"}]
            }}
        });
        for (field, value, valid) in [
            ("name", "Web", true),
            ("name", "Web_API", true),
            ("name", "Web-Api2", true),
            ("name", "Web_Api-V2", true),
            ("name", "Web-1", false),
            ("name", "Web__API", false),
            ("name", "Web--API", false),
            ("name", "Web_-API", false),
            ("name", "Web-_API", false),
            ("name", "_Web", false),
            ("name", "Web-", false),
            ("name", "Wéb", false),
            ("name", "", false),
            ("mount", "/", true),
            ("mount", "/%2A", true),
            ("mount", "/%241", true),
            ("mount", "/%7Bid%7D", true),
            ("mount", "/%252f", true),
            ("mount", "/caf%C3%A9", true),
            ("mount", "/v1/a-._~!&'()+,;=:@", true),
            ("mount", "/%", false),
            ("mount", "/%GG", false),
            ("mount", "/%C3%28", false),
            ("mount", "/%ED%A0%80", false),
            ("mount", "/%FF", false),
            ("mount", "/.", false),
            ("mount", "/a/%2e%2e", false),
            ("mount", "/a%2Fb", false),
            ("mount", "/a%5Cb", false),
            ("mount", "/%00", false),
            ("mount", "/%1F", false),
            ("mount", "/%7F", false),
            ("mount", "/café", false),
            ("mount", "/*", false),
            ("mount", "/$1", false),
            ("mount", "/?q=1", false),
            ("mount", "/#fragment", false),
            ("mount", "/v1/", false),
            ("mount", "//", false),
            ("mount", "/a//b", false),
            ("mount", "relative", false),
        ] {
            let mut router =
                json!({"name": "Web", "mount": "/", "auth": false, "cors": ["*", "custom-origin"]});
            router[field] = json!(value);
            let table = json!({"3000": router});
            manifest["components"]["app:main"]["nodeHttpRouters"] = table.clone();
            let yaml = serde_yaml::to_string(&manifest).unwrap();
            let errors = load_app_errors(&yaml);
            if valid {
                assert!(errors.is_empty(), "{field}={value:?}: {errors:#?}");
                let (app, _dir) = load_app_for_env(&yaml, "local", &[]);
                let name = parse_component_name("app:main");
                let component = app.component(&name);
                let app_raw::BuildCommand::External(command) = &component.build_commands()[0]
                else {
                    panic!("external command expected")
                };
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(
                        &command.env["GOLEM_NODE_HTTP_ROUTERS"]
                    )
                    .unwrap(),
                    table
                );
            } else {
                assert_eq!(errors.len(), 1, "{field}={value:?}: {errors:#?}");
                for expected in [
                    "app:main",
                    "golem.yaml",
                    "3000",
                    &format!("nodeHttpRouters.{field}"),
                ] {
                    assert!(errors[0].contains(expected), "{errors:#?}");
                }
            }
        }
        for (second_name, valid) in [("Web", false), ("web", true)] {
            manifest["components"]["app:main"]["nodeHttpRouters"] = json!({
                "3000": {"name": "Web", "mount": "/"},
                "3001": {"name": second_name, "mount": "/other"}
            });
            let errors = load_app_errors(&serde_yaml::to_string(&manifest).unwrap());
            assert_eq!(errors.is_empty(), valid, "{errors:#?}");
            if !valid {
                assert_eq!(errors.len(), 1);
                for expected in ["nodeHttpRouters.name", "Web", "3000", "3001"] {
                    assert!(errors[0].contains(expected), "{errors:#?}");
                }
            }
        }
    }

    #[test]
    fn node_http_router_effective_table_validation_preserves_raw_history() {
        let source = indoc! { r#"
            app: hello-app
            environments:
              local: { server: local }
            componentTemplates:
              unused:
                nodeHttpRouters:
                  "9000": { name: Bad-1, mount: /* }
              base:
                guestLanguage: ts
                nodeHttpRouters:
                  "3000": { name: Web, mount: /* }
                  "3001": { name: Web, mount: / }
                presets:
                  broken: {}
                  replaced:
                    nodeHttpRouters:
                      "3002": { name: Web, mount: /%252f }
                  cleared: { nodeHttpRouters: {} }
                  unused:
                    nodeHttpRouters:
                      "3003": { name: Bad-1, mount: /* }
            components:
              app:main:
                templates: base
                componentWasm: main.wasm
                build: [{ command: npx rollup -c }]
              app:other:
                templates: base
                componentWasm: other.wasm
        "# };
        assert!(!load_app_errors_with_selector(source, &selector("local", &["broken"])).is_empty());
        for (preset, expected) in [
            (
                "replaced",
                json!({"3002": {"name": "Web", "mount": "/%252f"}}),
            ),
            ("cleared", json!({})),
        ] {
            let (app, _dir) = load_app_for_env(source, "local", &[preset]);
            let name = parse_component_name("app:main");
            let component = app.component(&name);
            let trace = serde_json::to_value(component.layer_properties()).unwrap();
            assert_eq!(trace["nodeHttpRouters"]["value"], expected);
            let overrides: Vec<_> = trace["nodeHttpRouters"]["trace"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["type"] == "override")
                .collect();
            assert_eq!(overrides.len(), 2);
            assert_eq!(overrides[0]["value"]["3000"]["mount"], "/*");
            assert_eq!(overrides[0]["value"]["3001"]["name"], "Web");
            assert_eq!(overrides[1]["selection"], preset);
            assert_eq!(overrides[1]["value"], expected);
            assert!(trace.get("nodeHttpRoutersOrigin").is_none());
            let app_raw::BuildCommand::External(command) = &component.build_commands()[0] else {
                panic!("external command expected")
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&command.env["GOLEM_NODE_HTTP_ROUTERS"])
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn node_http_router_errors_identify_defining_file_layer_and_preset() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path().join("components.yaml");
        let template = tmp_dir.path().join("templates.yaml");
        fs::write(
            &root,
            indoc! { r#"
            app: hello-app
            environments:
              local: { server: local }
            components:
              app:main:
                templates: base
                componentWasm: main.wasm
        "# },
        )
        .unwrap();
        for (preset, defining_preset) in [
            (vec!["first", "second", "skip"], "second"),
            (vec!["second", "first", "skip"], "first"),
            (vec!["skip"], "app-env:local"),
            (vec![], "first"),
            (vec!["unmatched"], "first"),
        ] {
            fs::write(
                &template,
                indoc! { r#"
                componentTemplates:
                  base:
                    guestLanguage: ts
                    nodeHttpRouters:
                      "3000": { name: Bad-1, mount: / }
                    presets:
                      app-env:local:
                        nodeHttpRouters:
                          "3000": { name: Bad-1, mount: / }
                      first:
                        nodeHttpRouters:
                          "3000": { name: Bad-1, mount: / }
                      second:
                        nodeHttpRouters:
                          "3000": { name: Bad-1, mount: / }
                      skip: {}
                  unused:
                    presets:
                      unmatched: {}
            "# },
            )
            .unwrap();
            let raw_apps = vec![
                app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
                app_raw::ApplicationWithSource::from_yaml_file(&template).unwrap(),
            ];
            let (preload, warns, errors) =
                Application::preload_from_raw_apps(&raw_apps).into_product();
            assert!(warns.is_empty() && errors.is_empty());
            let preload = preload.unwrap();
            let (_, _, errors) = Application::from_raw_apps(
                tmp_dir.path().to_path_buf(),
                preload.application_name,
                preload.environments,
                preload.local_server,
                selector("local", &preset),
                raw_apps,
            )
            .into_product();
            let errors: Vec<String> = errors
                .into_iter()
                .map(strip_ansi_escapes::strip_str)
                .collect();
            assert_eq!(errors.len(), 1, "{errors:#?}");
            for expected in [
                "templates.yaml",
                "base",
                "app:main",
                defining_preset,
                "3000",
                "nodeHttpRouters.name",
            ] {
                assert!(errors[0].contains(expected), "{errors:#?}");
            }
            let source_context = errors[0]
                .lines()
                .find(|line| line.trim_start().starts_with("router source:"))
                .unwrap();
            assert!(
                source_context.trim_end().ends_with("templates.yaml"),
                "{errors:#?}"
            );
            let preset_context = errors[0]
                .lines()
                .find(|line| line.trim_start().starts_with("preset:"))
                .unwrap();
            assert!(
                preset_context.trim_end().ends_with(defining_preset),
                "{errors:#?}"
            );
        }
    }

    #[test]
    fn node_http_router_layers_replace_clear_and_reserve_build_configuration() {
        let source = indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
            componentTemplates:
              base:
                guestLanguage: ts
                nodeHttpRouters:
                  "3000": { name: Template, mount: /template }
                build:
                  - command: npx rollup -c
                    env: { GOLEM_NODE_HTTP_ROUTERS: authored, OTHER: retained }
                presets:
                  inherited: {}
                  debug:
                    nodeHttpRouters:
                      "3001": { name: Preset, mount: /preset, auth: true }
                  cleared:
                    nodeHttpRouters: {}
            components:
              app:main:
                templates: base
                componentWasm: main.wasm
        "# };
        for (preset, expected) in [
            (
                None,
                serde_json::json!({"3000": {"name": "Template", "mount": "/template"}}),
            ),
            (
                Some("debug"),
                serde_json::json!({"3001": {"name": "Preset", "mount": "/preset", "auth": true}}),
            ),
            (Some("cleared"), serde_json::json!({})),
        ] {
            let selected = preset.into_iter().collect::<Vec<_>>();
            let (app, _) = load_app_for_env(source, "local", &selected);
            let name = parse_component_name("app:main");
            let component = app.component(&name);
            let app_raw::BuildCommand::External(command) = &component.build_commands()[0] else {
                panic!("external command expected")
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&command.env["GOLEM_NODE_HTTP_ROUTERS"])
                    .unwrap(),
                expected
            );
            assert_eq!(command.env["OTHER"], "retained");
            assert!(!component.env().contains_key("GOLEM_NODE_HTTP_ROUTERS"));
        }
    }

    #[test]
    fn component_config_follows_template_environment_and_custom_preset_order() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            componentTemplates:
              base:
                config:
                  timeout: 10
                  attempts: 2
                presets:
                  app-env:local:
                    config:
                      timeout: 20
                  debug:
                    config:
                      timeout: 30

            components:
              app:main:
                templates: base
                componentWasm: main.wasm
        "# };

        let (app, _) = load_app_for_env(source, "local", &["debug"]);
        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);

        assert_eq!(
            component.config().as_ref(),
            Some(&serde_json::json!({"timeout": 30, "attempts": 2}))
        );
    }

    #[test]
    fn test_component_environment_preset_selected_by_environment_name() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
              cloud:
                server: cloud

            components:
              app:main:
                componentWasm: common.wasm
                env:
                  COMMON_ONLY: common
                presets:
                  app-env:local:
                    componentWasm: local.wasm
                    env:
                      ENV_ONLY: local
                  app-env:cloud:
                    componentWasm: cloud.wasm
                    env:
                      ENV_ONLY: cloud
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "cloud", &[]);

        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);

        assert_eq!(component.wasm(), app_tmp_dir.path().join("cloud.wasm"));
        assert_eq!(
            component.env().get("COMMON_ONLY").cloned(),
            Some("common".to_string())
        );
        assert_eq!(
            component.env().get("ENV_ONLY").cloned(),
            Some("cloud".to_string())
        );
        assert_eq!(
            component_applied_layers_trace(&component),
            vec![
                "app:main".to_string(),
                "app:main[app-env:cloud]".to_string(),
            ]
        );
    }

    #[test]
    fn tool_provision_resolution_follows_component_template_common_environment_custom_order() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            componentTemplates:
              tool-base:
                config:
                  templateOnly: true
                  nested: { winner: template }
                env:
                  TEMPLATE_ONLY: template

            components:
              app:main:
                componentWasm: main.wasm
                config:
                  componentOnly: true
                  nested: { winner: component }
                env:
                  VALUE: component

            tools:
              grep:
                templates: tool-base
                config:
                  commonOnly: true
                  nested: { winner: common }
                env:
                  VALUE: common
                presets:
                  app-env:local:
                    config:
                      environmentOnly: true
                      nested: { winner: environment }
                    env:
                      VALUE: environment
                  debug:
                    config:
                      customOnly: true
                      nested: { winner: custom }
                    env:
                      VALUE: custom
        "# };

        let (app, _tmp_dir) = load_app_for_env(source, "local", &["debug"]);
        let resolved = app
            .resolve_tool_provision(
                &ToolName::try_from("grep").unwrap(),
                &parse_component_name("app:main"),
            )
            .unwrap();
        let config = resolved.properties.config.unwrap();

        assert_eq!(config["componentOnly"], serde_json::json!(true));
        assert_eq!(config["templateOnly"], serde_json::json!(true));
        assert_eq!(config["commonOnly"], serde_json::json!(true));
        assert_eq!(config["environmentOnly"], serde_json::json!(true));
        assert_eq!(config["customOnly"], serde_json::json!(true));
        assert_eq!(config["nested"]["winner"], serde_json::json!("custom"));
        assert_eq!(resolved.properties.env["TEMPLATE_ONLY"], "template");
        assert_eq!(resolved.properties.env["VALUE"], "custom");
        assert_eq!(
            resolved
                .layer_properties
                .properties
                .applied_layers
                .iter()
                .map(|(id, selection)| match selection {
                    Some(selection) => format!("{id}[{selection}]"),
                    None => id.to_string(),
                })
                .collect::<Vec<_>>(),
            vec![
                "component:app:main",
                "tool:grep:template:tool-base",
                "tool:grep:common",
                "tool:grep:environment-presets[app-env:local]",
                "tool:grep:custom-presets[debug]",
            ]
        );
    }

    #[test]
    fn tool_provision_files_retain_their_defining_manifest_source() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path().join("golem.yaml");
        let template_source = tmp_dir.path().join("templates/component.yaml");
        let component_source = tmp_dir.path().join("components/component.yaml");
        std::fs::create_dir_all(template_source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(component_source.parent().unwrap()).unwrap();
        fs::write(
            &root,
            indoc! {r#"
                app: hello-app
                environments:
                  local:
                    server: local
                tools:
                  grep:
                    files:
                      - sourcePath: tool.txt
                        targetPath: /tool.txt
            "#},
        )
        .unwrap();
        fs::write(
            &template_source,
            indoc! {r#"
                componentTemplates:
                  component-base:
                    files:
                      - sourcePath: template.txt
                        targetPath: /template.txt
            "#},
        )
        .unwrap();
        fs::write(
            &component_source,
            indoc! {r#"
                components:
                  app:main:
                    templates: component-base
                    componentWasm: main.wasm
                    files:
                      - sourcePath: component.txt
                        targetPath: /component.txt
            "#},
        )
        .unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_file(&template_source).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_file(&component_source).unwrap(),
        ];
        let preload = Application::preload_from_raw_apps(&raw_apps)
            .into_product()
            .0
            .unwrap();
        let app = Application::from_raw_apps(
            tmp_dir.path().to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &[]),
            raw_apps,
        )
        .into_product()
        .0
        .unwrap();

        let resolved = app
            .resolve_tool_provision(
                &ToolName::try_from("grep").unwrap(),
                &parse_component_name("app:main"),
            )
            .unwrap();

        assert_eq!(resolved.properties.files.len(), 3);
        assert_eq!(resolved.properties.files[0].source, template_source);
        assert_eq!(resolved.properties.files[1].source, component_source);
        assert_eq!(resolved.properties.files[2].source, root);

        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);
        let sources = component
            .files()
            .iter()
            .map(|file| file.source.as_url().to_file_path().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            sources,
            [
                template_source.parent().unwrap().join("template.txt"),
                component_source.parent().unwrap().join("component.txt"),
            ]
        );
    }

    #[test]
    fn agent_files_retain_each_layer_source_and_merge_order() {
        for mode in ["append", "prepend", "replace"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("golem.yaml");
            let template = dir.path().join("templates/golem.yaml");
            let agent_template = dir.path().join("agent-template/golem.yaml");
            let component = dir.path().join("components/golem.yaml");
            let agent_source = dir.path().join("agents/golem.yaml");
            for path in [&template, &agent_template, &component, &agent_source] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            fs::write(
                &root,
                "app: provenance\nenvironments:\n  local:\n    server: local\n",
            )
            .unwrap();
            fs::write(&template, "componentTemplates:\n  base:\n    files:\n    - sourcePath: shared.txt\n      targetPath: /template.txt\n").unwrap();
            fs::write(&agent_template, "componentTemplates:\n  agent-base:\n    files:\n    - sourcePath: shared.txt\n      targetPath: /agent-template.txt\n").unwrap();
            fs::write(&component, "components:\n  app:main:\n    templates: base\n    dir: build\n    componentWasm: main.wasm\n    files:\n    - sourcePath: shared.txt\n      targetPath: /component.txt\n").unwrap();
            fs::write(&agent_source, format!(
                "agents:\n  Reader:\n    templates: agent-base\n    files:\n    - sourcePath: shared.txt\n      targetPath: /agent.txt\n    presets:\n      app-env:local:\n        filesMergeMode: prepend\n        files:\n        - sourcePath: environment.txt\n          targetPath: /environment.txt\n      debug:\n        filesMergeMode: {mode}\n        files:\n        - sourcePath: debug.txt\n          targetPath: /debug.txt\n"
            )).unwrap();
            let declarations = [
                (&template, "shared.txt", "template bytes"),
                (&component, "shared.txt", "component bytes"),
                (&agent_template, "shared.txt", "agent template bytes"),
                (&agent_source, "shared.txt", "agent bytes"),
                (&agent_source, "environment.txt", "environment bytes"),
                (&agent_source, "debug.txt", "debug bytes"),
            ];
            for (source, file, bytes) in declarations {
                fs::write(source.parent().unwrap().join(file), bytes).unwrap();
            }
            let raw_apps = [&root, &template, &agent_template, &component, &agent_source]
                .into_iter()
                .map(|source| app_raw::ApplicationWithSource::from_yaml_file(source).unwrap())
                .collect::<Vec<_>>();
            let preload = Application::preload_from_raw_apps(&raw_apps)
                .into_product()
                .0
                .unwrap();
            let (app, _, errors) = Application::from_raw_apps(
                dir.path().into(),
                preload.application_name,
                preload.environments,
                preload.local_server,
                selector("local", &["debug"]),
                raw_apps,
            )
            .into_product();
            assert!(errors.is_empty(), "{errors:?}");
            let app = app.unwrap();
            let name = parse_component_name("app:main");
            assert_eq!(
                app.component(&name).component_dir(),
                component.parent().unwrap().join("build")
            );
            with_resolved_agent(&app, "app:main", "Reader", |agent| {
                let expected = match mode {
                    "append" => vec![4, 0, 1, 2, 3, 5],
                    "prepend" => vec![5, 4, 0, 1, 2, 3],
                    "replace" => vec![5],
                    _ => unreachable!(),
                };
                assert_eq!(agent.files().len(), expected.len());
                for (file, index) in agent.files().iter().zip(expected) {
                    let (source, path, bytes) = declarations[index];
                    assert_eq!(&file.source, source);
                    assert_eq!(file.file.source_path, path);
                    assert_eq!(
                        fs::read_to_string(
                            file.source.parent().unwrap().join(&file.file.source_path)
                        )
                        .unwrap(),
                        bytes
                    );
                }
            });
        }
    }

    #[test]
    fn tool_template_files_retain_the_template_manifest_source() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path().join("golem.yaml");
        let template_source = tmp_dir.path().join("templates/tools.yaml");
        let component_source = tmp_dir.path().join("components/component.yaml");
        std::fs::create_dir_all(template_source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(component_source.parent().unwrap()).unwrap();
        fs::write(
            &root,
            indoc! {r#"
                app: hello-app
                environments:
                  local:
                    server: local
                tools:
                  grep:
                    templates: tool-base
            "#},
        )
        .unwrap();
        fs::write(
            &template_source,
            indoc! {r#"
                componentTemplates:
                  tool-base:
                    files:
                      - sourcePath: template.txt
                        targetPath: /template.txt
            "#},
        )
        .unwrap();
        fs::write(
            &component_source,
            indoc! {r#"
                components:
                  app:main:
                    componentWasm: main.wasm
            "#},
        )
        .unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_file(&template_source).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_file(&component_source).unwrap(),
        ];
        let preload = Application::preload_from_raw_apps(&raw_apps)
            .into_product()
            .0
            .unwrap();
        let app = Application::from_raw_apps(
            tmp_dir.path().to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &[]),
            raw_apps,
        )
        .into_product()
        .0
        .unwrap();

        let resolved = app
            .resolve_tool_provision(
                &ToolName::try_from("grep").unwrap(),
                &parse_component_name("app:main"),
            )
            .unwrap();

        assert_eq!(resolved.properties.files.len(), 1);
        assert_eq!(resolved.properties.files[0].source, template_source);
    }

    #[test]
    fn malformed_tool_declarations_are_reported_together() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
            components:
              app:main:
                componentWasm: main.wasm
            tools:
              middleware: {}
              Bad_Name: {}
              grep:
                unsupported: true
        "# });

        assert_eq!(errors.len(), 2, "unexpected errors: {errors:#?}");
        assert!(errors.iter().any(|error| error.contains("InvalidName")));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("InvalidDeclaration"))
        );
    }

    #[test]
    fn duplicate_tool_declaration_is_reported_when_the_first_declaration_is_malformed() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path().join("golem.yaml");
        let included = tmp_dir.path().join("included.yaml");
        fs::write(
            &root,
            indoc! {r#"
                app: hello-app
                environments:
                  local:
                    server: local
                components:
                  app:main:
                    componentWasm: main.wasm
                tools:
                  grep:
                    unsupported: true
            "#},
        )
        .unwrap();
        fs::write(
            &included,
            indoc! {r#"
                tools:
                  grep: {}
            "#},
        )
        .unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_file(&included).unwrap(),
        ];
        let preload = Application::preload_from_raw_apps(&raw_apps)
            .into_product()
            .0
            .unwrap();
        let (_, _, errors) = Application::from_raw_apps(
            tmp_dir.path().to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &[]),
            raw_apps,
        )
        .into_product();

        assert!(
            errors
                .iter()
                .any(|error| error.contains("InvalidDeclaration")),
            "unexpected errors: {errors:#?}"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("DuplicateDeclaration")),
            "unexpected errors: {errors:#?}"
        );
    }

    #[test]
    fn mcp_imports_keep_order_and_reject_duplicate_environment_sources() {
        let source = indoc! {r#"
            app: hello-app
            environments:
              local:
                server: local
            components:
              app:main:
                componentWasm: main.wasm
            mcp:
              imports:
                local:
                  - url: https://z.example/mcp
                  - url: https://a.example/mcp
        "#};
        let (app, _dir) = load_app(source, &selector("local", &[]));
        assert_eq!(
            app.mcp_imports(&EnvironmentName("local".into()))
                .unwrap()
                .iter()
                .map(|import| import.import.url.as_str())
                .collect::<Vec<_>>(),
            ["https://z.example/mcp", "https://a.example/mcp"]
        );

        let dir = tempfile::tempdir().unwrap();
        let apps = vec![
            app_raw::ApplicationWithSource::from_yaml_string(dir.path().join("golem.yaml"), source)
                .unwrap(),
            app_raw::ApplicationWithSource::from_yaml_string(
                dir.path().join("included.yaml"),
                "mcp:\n  imports:\n    local: []\n",
            )
            .unwrap(),
        ];
        let preload = Application::preload_from_raw_apps(&apps)
            .into_product()
            .0
            .unwrap();
        let (_, _, errors) = Application::from_raw_apps(
            dir.path().to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &[]),
            apps,
        )
        .into_product();
        assert!(
            errors.iter().any(|error| error.contains("mcp.imports")),
            "{errors:?}"
        );

        let duplicate_names = source.replace("- url:", "- name: same\n        url:");
        let apps = vec![
            app_raw::ApplicationWithSource::from_yaml_string(
                dir.path().join("golem.yaml"),
                &duplicate_names,
            )
            .unwrap(),
        ];
        let preload = Application::preload_from_raw_apps(&apps)
            .into_product()
            .0
            .unwrap();
        let (_, _, errors) = Application::from_raw_apps(
            dir.path().to_path_buf(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("local", &[]),
            apps,
        )
        .into_product();
        assert!(
            errors
                .iter()
                .any(|error| error.contains("Duplicate MCP import name 'same'")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_component_custom_template_single_is_applied() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            componentTemplates:
              custom-template:
                componentWasm: template-common.wasm
                env:
                  KEY: template-common
                  TEMPLATE_COMMON_ONLY: template-common
                presets:
                  app-env:local:
                    componentWasm: template-env.wasm
                    env:
                      KEY: template-env
                      TEMPLATE_ENV_ONLY: template-env
                  debug:
                    componentWasm: template-custom.wasm
                    env:
                      KEY: template-custom
                      TEMPLATE_CUSTOM_ONLY: template-custom

            components:
              app:main:
                templates: custom-template
                env:
                  COMPONENT_ONLY: component
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);

        assert_eq!(
            component_applied_layers_trace(&component),
            vec![
                "custom-template".to_string(),
                "custom-template[app-env:local]".to_string(),
                "custom-template[debug]".to_string(),
                "app:main".to_string(),
            ]
        );
        assert_eq!(
            component.wasm(),
            app_tmp_dir.path().join("template-custom.wasm")
        );
        assert_eq!(
            component.env().get("KEY").cloned(),
            Some("template-custom".to_string())
        );
        assert_eq!(
            component.env().get("TEMPLATE_COMMON_ONLY").cloned(),
            Some("template-common".to_string())
        );
        assert_eq!(
            component.env().get("TEMPLATE_ENV_ONLY").cloned(),
            Some("template-env".to_string())
        );
        assert_eq!(
            component.env().get("TEMPLATE_CUSTOM_ONLY").cloned(),
            Some("template-custom".to_string())
        );
        assert_eq!(
            component.env().get("COMPONENT_ONLY").cloned(),
            Some("component".to_string())
        );
    }

    #[test]
    fn test_component_custom_template_multiple_are_applied_in_order() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            componentTemplates:
              template-a:
                componentWasm: template-a-common.wasm
                env:
                  KEY: template-a-common
                presets:
                  app-env:local:
                    componentWasm: template-a-env.wasm
                    env:
                      KEY: template-a-env
                  debug:
                    componentWasm: template-a-custom.wasm
                    env:
                      KEY: template-a-custom
                      A_ONLY: template-a-custom
              template-b:
                componentWasm: template-b-common.wasm
                env:
                  KEY: template-b-common
                presets:
                  app-env:local:
                    componentWasm: template-b-env.wasm
                    env:
                      KEY: template-b-env
                  debug:
                    componentWasm: template-b-custom.wasm
                    env:
                      KEY: template-b-custom
                      B_ONLY: template-b-custom

            components:
              app:main:
                templates: [template-a, template-b]
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);

        assert_eq!(
            component.wasm(),
            app_tmp_dir.path().join("template-b-custom.wasm")
        );
        assert_eq!(
            component.env().get("KEY").cloned(),
            Some("template-b-custom".to_string())
        );
        assert_eq!(
            component.env().get("A_ONLY").cloned(),
            Some("template-a-custom".to_string())
        );
        assert_eq!(
            component.env().get("B_ONLY").cloned(),
            Some("template-b-custom".to_string())
        );
        assert_eq!(
            component_applied_layers_trace(&component),
            vec![
                "template-a".to_string(),
                "template-a[app-env:local]".to_string(),
                "template-a[debug]".to_string(),
                "template-b".to_string(),
                "template-b[app-env:local]".to_string(),
                "template-b[debug]".to_string(),
                "app:main".to_string(),
            ]
        );
    }

    #[test]
    fn test_component_guest_language_comes_from_templates() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            componentTemplates:
              base:
                guestLanguage: ts
                componentWasm: base.wasm
              derived:
                templates: base
              same-language:
                guestLanguage: ts
              rust-helpers:
                componentWasm: helpers.wasm

            components:
              app:direct:
                templates: base
              app:inherited:
                templates: derived
              app:same-language-twice:
                templates: [base, same-language]
              app:no-language:
                templates: rust-helpers
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

        for (component_name, expected) in [
            ("app:direct", Some(GuestLanguage::TypeScript)),
            ("app:inherited", Some(GuestLanguage::TypeScript)),
            ("app:same-language-twice", Some(GuestLanguage::TypeScript)),
            ("app:no-language", None),
        ] {
            let component_name = parse_component_name(component_name);
            assert_eq!(
                app.component(&component_name).guest_language(),
                expected,
                "{component_name}"
            );
        }
    }

    #[test]
    fn test_component_templates_with_conflicting_guest_languages_are_rejected() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            componentTemplates:
              ts-template:
                guestLanguage: ts
                componentWasm: main.wasm
              rust-template:
                guestLanguage: rust

            components:
              app:main:
                templates: [ts-template, rust-template]
        "# });

        assert_eq!(errors.len(), 1, "unexpected errors: {errors:#?}");
        assert!(
            errors[0].contains("Conflicting guest languages"),
            "unexpected error: {}",
            errors[0]
        );
        assert!(errors[0].contains("template:rust-template:common"));
        assert!(errors[0].contains("template:ts-template:common"));
    }

    #[test]
    fn test_component_templates_with_shared_parent_are_rejected() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            componentTemplates:
              base:
                componentWasm: base.wasm
              template-a:
                templates: base
              template-b:
                templates: base

            components:
              app:main:
                templates: [template-a, template-b]
        "# });

        assert_eq!(errors.len(), 1, "unexpected errors: {errors:#?}");
        assert!(
            errors[0].contains(
                "Template base is inherited by app:main through multiple paths: \
                 template-a -> base and template-b -> base"
            ),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[test]
    fn test_agent_templates_with_shared_parent_are_rejected() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            componentTemplates:
              base:
                env:
                  BASE: base
              derived:
                templates: base

            components:
              app:main:
                componentWasm: main.wasm

            agents:
              FooAgent:
                templates: [base, derived]
        "# };

        let (app, _tmp_dir) = load_app_for_env(source, "local", &[]);
        let err = resolve_agents_for(&app, "app:main", "FooAgent").unwrap_err();
        let err = strip_ansi_escapes::strip_str(format!("{err:#}"));

        assert!(
            err.contains(
                "Template base is inherited by agent FooAgent through multiple paths: \
                 base and derived -> base"
            ),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn test_tool_templates_with_shared_parent_are_rejected() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            componentTemplates:
              base:
                env:
                  BASE: base
              derived:
                templates: base

            components:
              app:main:
                componentWasm: main.wasm

            tools:
              grep:
                templates: [base, derived]
        "# };

        let (app, _tmp_dir) = load_app_for_env(source, "local", &[]);
        let err = app
            .resolve_tool_provision(
                &ToolName::try_from("grep").unwrap(),
                &parse_component_name("app:main"),
            )
            .unwrap_err();
        let err = strip_ansi_escapes::strip_str(format!("{err:#}"));

        assert!(
            err.contains(
                "Template base is inherited by tool grep through multiple paths: \
                 base and derived -> base"
            ),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn test_root_level_agents_are_accepted() {
        let source = indoc! { r#"
            app: hello-app

            agents:
              test-agent:
                config:
                  a: 1

            components:
              app:main:
                componentWasm: dummy-component.wasm
        "# };

        let result = app_raw::Application::from_yaml_str(source);
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[test]
    fn bridge_sdk_output_dir_is_base_for_per_agent_external_targets() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              rust:
                external:
                  agents:
                    - AlphaAgent
                    - BetaAgent
                  outputDir: bridge-sdk/rust
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);
        let alpha_agent = parse_agent_type_name("AlphaAgent");
        let beta_agent = parse_agent_type_name("BetaAgent");

        assert_eq!(
            app.bridge_sdk_dir(
                &alpha_agent,
                crate::model::language::GuestLanguage::Rust,
                BridgeMode::External
            ),
            app_tmp_dir
                .path()
                .join("bridge-sdk/rust")
                .join(bridge_client_directory_name(
                    &alpha_agent,
                    BridgeMode::External
                ))
        );
        assert_eq!(
            app.bridge_sdk_dir(
                &beta_agent,
                crate::model::language::GuestLanguage::Rust,
                BridgeMode::External
            ),
            app_tmp_dir
                .path()
                .join("bridge-sdk/rust")
                .join(bridge_client_directory_name(
                    &beta_agent,
                    BridgeMode::External
                ))
        );
    }

    #[test]
    fn bridge_sdk_output_dir_is_mode_separated_for_guest_targets() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              rust:
                external:
                  agents:
                    - AlphaAgent
                internal:
                  agents:
                    - AlphaAgent
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
        let alpha_agent = parse_agent_type_name("AlphaAgent");

        assert_eq!(
            app.bridge_sdk_dir(
                &alpha_agent,
                crate::model::language::GuestLanguage::Rust,
                BridgeMode::External
            ),
            app.temp_dir()
                .join("bridge-sdk")
                .join("rust")
                .join(bridge_client_directory_name(
                    &alpha_agent,
                    BridgeMode::External
                ))
        );
        assert_eq!(
            app.bridge_sdk_dir(
                &alpha_agent,
                crate::model::language::GuestLanguage::Rust,
                BridgeMode::Guest
            ),
            app.temp_dir()
                .join("bridge-sdk")
                .join("rust")
                .join("internal")
                .join(bridge_client_directory_name(
                    &alpha_agent,
                    BridgeMode::Guest
                ))
        );
    }

    #[test]
    fn bridge_sdk_output_dir_uses_guest_output_dir_as_per_agent_base() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              rust:
                internal:
                  agents:
                    - AlphaAgent
                  outputDir: bridge-sdk/rust-guest
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);
        let alpha_agent = parse_agent_type_name("AlphaAgent");

        assert_eq!(
            app.bridge_sdk_dir(
                &alpha_agent,
                crate::model::language::GuestLanguage::Rust,
                BridgeMode::Guest
            ),
            app_tmp_dir
                .path()
                .join("bridge-sdk/rust-guest")
                .join(bridge_client_directory_name(
                    &alpha_agent,
                    BridgeMode::Guest
                ))
        );
    }

    #[test]
    fn bridge_sdk_guest_tools_are_accepted_and_use_tool_bridge_dir() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              rust:
                internal:
                  tools:
                    - MyTool
                  outputDir: bridge-sdk/rust-guest
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);

        assert_eq!(
            app.tool_bridge_sdk_dir("MyTool", crate::model::language::GuestLanguage::Rust),
            app_tmp_dir.path().join("bridge-sdk/rust-guest").join(
                crate::bridge_gen::tool_bridge_client_directory_name("MyTool")
            )
        );

        let used_modes = app.bridge_sdks().for_all_used_modes().collect::<Vec<_>>();
        assert_eq!(used_modes.len(), 1);
        assert_eq!(used_modes[0].0, crate::model::language::GuestLanguage::Rust);
        assert_eq!(used_modes[0].1, BridgeMode::Guest);
    }

    #[test]
    fn rust_bridge_configuration_requires_agents_for_both_modes() {
        for mode in ["external", "internal"] {
            let errors = load_app_errors(&format!(
                r#"
app: configured-{mode}
environments:
  local:
    server: local
components:
  app:main:
    componentWasm: main.wasm
bridge:
  rust:
    {mode}:
      additionalDerives: [".*=Clone"]
"#,
            ));
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("require an agent selection")),
                "{mode}: {errors:#?}"
            );
        }
    }

    #[test]
    fn rust_bridge_manifest_is_normalized_during_application_ingestion() {
        let (app, app_tmp_dir) = load_app_for_env(
            indoc! {r#"
                app: normalized-rust-bridge
                environments:
                  local:
                    server: local
                components:
                  app:main:
                    componentWasm: main.wasm
                bridge:
                  rust:
                    external:
                      agents: [Counter]
                      outputDir: generated/rust
                      additionalDerives: ["^Counter=Eq"]
                      additionalDependencies:
                        custom-derive: { path: derive-fixture }
            "#},
            "local",
            &[],
        );
        let targets = app
            .bridge_sdks()
            .get(GuestLanguage::Rust, BridgeMode::External)
            .unwrap();
        let expected_output_dir = app_tmp_dir.path().join("generated/rust");

        assert_eq!(
            targets.output_dir.as_deref(),
            Some(expected_output_dir.as_path())
        );
        let config = serde_json::to_string(targets.generator_config.rust().unwrap()).unwrap();
        assert!(config.contains("^Counter"), "{config}");
        let expected_dependency = app_tmp_dir
            .path()
            .join("derive-fixture")
            .to_string_lossy()
            .into_owned();
        assert!(config.contains(&expected_dependency), "{config}");
    }

    #[test]
    fn output_only_bridge_entry_is_retained_as_a_custom_generation_default() {
        let (app, app_tmp_dir) = load_app_for_env(
            indoc! {r#"
                app: output-only-rust-bridge
                environments:
                  local:
                    server: local
                components:
                  app:main:
                    componentWasm: main.wasm
                bridge:
                  rust:
                    external:
                      outputDir: generated/rust
            "#},
            "local",
            &[],
        );
        let targets = app
            .bridge_sdks()
            .get(GuestLanguage::Rust, BridgeMode::External)
            .unwrap();
        let expected_output_dir = app_tmp_dir.path().join("generated/rust");
        assert_eq!(
            targets.output_dir.as_deref(),
            Some(expected_output_dir.as_path())
        );
        assert_eq!(app.bridge_sdks().for_all_used_modes().count(), 0);

        let agent_name = AgentTypeName("ShoppingCart".into());
        assert_eq!(
            app.bridge_sdk_dir(&agent_name, GuestLanguage::Rust, BridgeMode::External),
            expected_output_dir.join(bridge_client_directory_name(
                &agent_name,
                BridgeMode::External,
            ))
        );
    }

    #[test]
    fn moonbit_bridge_sdk_guest_tools_are_accepted_and_use_tool_bridge_dir() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              moonbit:
                internal:
                  tools:
                    - MyTool
                  outputDir: bridge-sdk/moonbit-guest
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);

        assert_eq!(
            app.tool_bridge_sdk_dir("MyTool", crate::model::language::GuestLanguage::MoonBit),
            app_tmp_dir.path().join("bridge-sdk/moonbit-guest").join(
                crate::bridge_gen::tool_bridge_client_directory_name("MyTool")
            )
        );

        let used_modes = app.bridge_sdks().for_all_used_modes().collect::<Vec<_>>();
        assert_eq!(used_modes.len(), 1);
        assert_eq!(
            used_modes[0].0,
            crate::model::language::GuestLanguage::MoonBit
        );
        assert_eq!(used_modes[0].1, BridgeMode::Guest);
    }

    #[test]
    fn component_dependencies_are_agent_and_tool_guest_bridge_targets() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:provider:
                componentWasm: provider.wasm

              app:main:
                componentWasm: dummy-component.wasm
                dependencies:
                  agents:
                    - app:provider/ShoppingCart
                  tools:
                    - component: app:provider
                      name: grep
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
        let component_name = parse_component_name("app:main");
        let component = app.component(&component_name);
        let dependencies = &component.properties().dependencies;

        assert_eq!(
            dependencies,
            &vec![
                ComponentDependency::Agent {
                    component_name: parse_component_name("app:provider"),
                    agent_type_name: parse_agent_type_name("ShoppingCart"),
                },
                ComponentDependency::Tool {
                    source: SubjectSource::Local {
                        component_name: parse_component_name("app:provider"),
                    },
                    tool_name: ToolName::try_from("grep").unwrap(),
                },
            ]
        );
    }

    #[test]
    fn remote_release_manifest_sources_parse_canonically() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            toolReleases:
              local:
                local-tool: {}

            components:
              app:provider:
                componentWasm: provider.wasm
              app:consumer:
                componentWasm: consumer.wasm
                dependencies:
                  tools:
                    - pinned-tool
                    - remote-tool

            tools:
              local-tool:
                component: app:provider
              pinned-tool:
                release:
                  releaseId: 00000000-0000-0000-0000-000000000001
              remote-tool:
                release:
                  account: publisher@example.com
                  name: remote-tool
                  version: 1.2.3

            bridge:
              rust:
                internal:
                  tools:
                    - local-tool
                    - pinned-tool
        "# };

        let (app, _) = load_app_for_env(source, "local", &[]);
        assert_eq!(
            app.selected_published_tools().collect::<Vec<_>>(),
            ["local-tool"]
        );
        assert_eq!(app.remote_release_references().count(), 2);
        assert!(app.requires_remote_release_bridge_metadata());

        let component_name = parse_component_name("app:consumer");
        let component = app.component(&component_name);
        let dependencies = &component.properties().dependencies;
        assert!(matches!(
            &dependencies[0],
            ComponentDependency::Tool {
                source: SubjectSource::RemoteRelease,
                tool_name,
            } if tool_name.as_str() == "pinned-tool"
        ));
        assert!(matches!(
            &dependencies[1],
            ComponentDependency::Tool {
                source: SubjectSource::RemoteRelease,
                tool_name,
            } if tool_name.as_str() == "remote-tool"
        ));
    }

    fn deployed_releases(app: &Application) -> Vec<(String, app_raw::RegistrySubject)> {
        app.deployed_remote_release_references()
            .map(|(name, release)| (name.to_string(), release.clone()))
            .collect()
    }

    fn deployed_tool_names(app: &Application, native_default_tools: &[&str]) -> Vec<String> {
        let native_default_tools = native_default_tools
            .iter()
            .map(|name| ToolName::try_from(*name).unwrap())
            .collect();
        app.deployed_tool_declarations(&native_default_tools)
            .keys()
            .map(ToString::to_string)
            .collect()
    }

    fn environment_filesystem_access(
        app: &Application,
        native_default_tools: &[&str],
    ) -> Vec<(String, ToolFilesystemAccess)> {
        let native_default_tools = native_default_tools
            .iter()
            .map(|name| ToolName::try_from(*name).unwrap())
            .collect();
        app.deployed_environment_tool_bindings(&native_default_tools)
            .unwrap()
            .into_iter()
            .map(|(name, binding)| (name, binding.filesystem_access))
            .collect()
    }

    #[test]
    fn default_tools_do_not_synthesize_environment_bindings() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);

        assert!(environment_filesystem_access(&app, &[]).is_empty());
    }

    #[test]
    fn declaration_presets_own_tool_policy() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
              restricted:
                server: local
            tools:
              bash:
                filesystemAccess: allowed
                presets:
                  app-env:restricted:
                    filesystemAccess: denied
        "#};

        let (app, _dir) = load_app_for_env(source, "local", &[]);
        assert_eq!(
            environment_filesystem_access(&app, &[]),
            [("bash".to_string(), ToolFilesystemAccess::Allowed)]
        );

        let (app, _dir) = load_app_for_env(source, "restricted", &[]);
        assert_eq!(
            environment_filesystem_access(&app, &[]),
            [("bash".to_string(), ToolFilesystemAccess::Denied)]
        );
    }

    #[test]
    fn a_native_default_does_not_replace_explicit_declaration_policy() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
              explicit:
                server: local
            tools:
              bash:
                presets:
                  app-env:explicit:
                    secretKeysReadable: []
        "#};

        let (app, _dir) = load_app_for_env(source, "local", &[]);
        assert_eq!(
            environment_filesystem_access(&app, &["bash"]),
            [("bash".into(), ToolFilesystemAccess::Unset)]
        );

        let (app, _dir) = load_app_for_env(source, "explicit", &[]);
        assert_eq!(
            environment_filesystem_access(&app, &["bash"]),
            [("bash".into(), ToolFilesystemAccess::Unset)]
        );
        let bindings = app.environment_tool_bindings().unwrap();
        let manifest_binding = &bindings["bash"];
        assert!(!manifest_binding.secret_keys_readable.is_empty());
        let (app, _dir) = load_app_for_env(source, "local", &[]);
        assert!(
            app.environment_tool_bindings().unwrap()["bash"]
                .secret_keys_readable
                .is_empty()
        );
    }

    #[test]
    fn caller_lists_do_not_own_declaration_policy() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
            components:
              app:main:
                componentWasm: main.wasm
            tools:
              bash:
                filesystemAccess: allowed
            agents:
              Shell:
                tools: [bash]
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);

        assert!(deployed_releases(&app).is_empty());
        assert_eq!(
            environment_filesystem_access(&app, &[]),
            [("bash".to_string(), ToolFilesystemAccess::Allowed)]
        );
        with_resolved_agent(&app, "app:main", "Shell", |agent| {
            assert_eq!(
                agent.tool_bindings()["bash"].filesystem_access,
                ToolFilesystemAccess::Unset
            );
        });
    }

    #[test]
    fn default_tools_take_no_part_in_a_build() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
            bridge:
              rust:
                internal:
                  tools: "*"
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);

        assert_eq!(app.remote_release_references().count(), 0);
        assert!(!app.known_application_tool_names().contains("bash"));
        assert!(!app.requires_remote_release_bridge_metadata());
        assert!(app.environment_tool_bindings().unwrap().is_empty());
    }

    #[test]
    fn a_deployment_registers_only_explicit_declarations() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
            tools:
              search:
                release:
                  account: publisher@example.com
                  name: search
                  version: 1.0.0
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);

        assert_eq!(deployed_tool_names(&app, &[]), ["search"]);
        assert_eq!(deployed_tool_names(&app, &["bash"]), ["search"]);
        assert_eq!(deployed_tool_names(&app, &["search"]), ["search"]);
        assert!(
            app.resolve_remote_tool_provision(&ToolName::try_from("bash").unwrap())
                .is_err()
        );
    }

    #[test]
    fn a_native_tool_of_the_server_takes_the_place_of_a_default_tool() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
              none:
                server: local
                tools:
                  defaults: []
        "#};
        let bash = ToolName::try_from("bash").unwrap();
        let native = BTreeSet::from([bash.clone(), ToolName::try_from("native-search").unwrap()]);

        let (app, _dir) = load_app_for_env(source, "local", &[]);
        assert_eq!(
            app.default_tools_with_a_native_tool(&native),
            BTreeSet::from([bash])
        );
        assert!(
            app.default_tools_with_a_native_tool(&BTreeSet::new())
                .is_empty()
        );

        // A default tool that the environment does not select is not there to be replaced.
        let (app, _dir) = load_app_for_env(source, "none", &[]);
        assert!(app.default_tools_with_a_native_tool(&native).is_empty());
    }

    #[test]
    fn an_unrestricted_declaration_preserves_omitted_key_scopes() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
            tools:
              bash: {}
        "#};

        // A binding without a scope reads what its agent reads.
        let (app, _dir) = load_app_for_env(source, "local", &[]);
        let bindings = app
            .deployed_environment_tool_bindings(&BTreeSet::new())
            .unwrap();
        let bash = &bindings["bash"];
        assert!(bash.config_keys_readable.is_empty());
        assert!(bash.secret_keys_readable.is_empty());
        assert!(bash.secret_keys_revealable.is_empty());
    }

    #[test]
    fn declaration_environment_presets_limit_key_scopes() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              none:
                server: local
              some:
                server: local
            tools:
              bash:
                presets:
                  app-env:none:
                    configKeysReadable: []
                    secretKeysReadable: []
                    secretKeysRevealable: []
                  app-env:some:
                    secretKeysReadable:
                      - credentials.github.token
        "#};
        let no_config_keys = app_raw::ManifestConfigKeyScope::Keys(vec![]);
        let no_secrets = app_raw::ManifestSecretKeyScope::Keys(vec![]);

        let (app, _dir) = load_app_for_env(source, "none", &[]);
        let bindings = app
            .deployed_environment_tool_bindings(&BTreeSet::new())
            .unwrap();
        let bash = &bindings["bash"];
        assert_eq!(bash.config_keys_readable, [no_config_keys]);
        assert_eq!(bash.secret_keys_readable, std::slice::from_ref(&no_secrets));
        assert_eq!(
            bash.secret_keys_revealable,
            std::slice::from_ref(&no_secrets)
        );

        // A scope that the manifest does not write stays without a limit.
        let (app, _dir) = load_app_for_env(source, "some", &[]);
        let bindings = app
            .deployed_environment_tool_bindings(&BTreeSet::new())
            .unwrap();
        let bash = &bindings["bash"];
        assert!(bash.config_keys_readable.is_empty());
        assert_eq!(
            bash.secret_keys_readable,
            [app_raw::ManifestSecretKeyScope::Keys(vec![
                "credentials.github.token".to_string()
            ])]
        );
        assert!(bash.secret_keys_revealable.is_empty());
    }

    #[test]
    fn default_names_do_not_imply_releases() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);

        assert!(deployed_releases(&app).is_empty());
    }

    #[test]
    fn default_tools_are_selected_per_environment() {
        let source = indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
                tools:
                  defaults: []
              staging:
                server: local
                tools:
                  defaults: "*"
              listed:
                server: local
                tools:
                  defaults: [bash]
              restricted:
                server: local
                tools:
                  defaults: [bash]
        "#};

        let (app, _dir) = load_app_for_env(source, "local", &[]);
        assert_eq!(deployed_releases(&app), []);
        assert_eq!(environment_filesystem_access(&app, &[]), []);

        for environment in ["staging", "listed", "restricted"] {
            let (app, _dir) = load_app_for_env(source, environment, &[]);
            assert!(deployed_releases(&app).is_empty(), "{environment}");
        }

        let (app, _dir) = load_app_for_env(source, "restricted", &[]);
        assert!(environment_filesystem_access(&app, &[]).is_empty());
        let (app, _dir) = load_app_for_env(source, "listed", &[]);
        assert!(environment_filesystem_access(&app, &[]).is_empty());
        assert!(app.environment_tool_bindings().unwrap().is_empty());
    }

    #[test]
    fn an_environment_selects_all_none_or_some_of_the_default_tools() {
        let tool = |name| golem_common::model::tool::DefaultTool {
            name,
            version: "1.0.0",
            filesystem_access: ToolFilesystemAccess::Allowed,
        };
        let default_tools = [tool("bash"), tool("git")];
        let list = |names: &[&str]| {
            Some(app_raw::ManifestDefaultTools::Names(
                names.iter().map(|name| name.to_string()).collect(),
            ))
        };
        let selected = |selection: Option<app_raw::ManifestDefaultTools>| {
            super::selected_default_tools(selection.as_ref(), &default_tools)
                .into_iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>()
        };

        assert_eq!(selected(None), ["bash", "git"]);
        assert_eq!(
            selected(Some(app_raw::ManifestDefaultTools::All("*".to_string()))),
            ["bash", "git"]
        );
        assert_eq!(selected(list(&[])), Vec::<&str>::new());
        assert_eq!(selected(list(&["bash"])), ["bash"]);
        assert_eq!(selected(list(&["git", "bash"])), ["bash", "git"]);

        assert_eq!(
            super::unknown_default_tool_names(list(&["git", "grep"]).as_ref(), &default_tools),
            ["grep"]
        );
        assert!(super::unknown_default_tool_names(None, &default_tools).is_empty());
    }

    #[test]
    fn a_name_that_is_not_a_default_tool_is_a_manifest_error() {
        let errors = load_app_errors(indoc! {r#"
            app: plain-app
            environments:
              local:
                server: local
              staging:
                server: local
                tools:
                  defaults: [bash, grep]
        "#});

        assert!(
            errors.iter().any(|error| error
                .contains("Environment staging selects 'grep' in tools.defaults")),
            "{errors:?}"
        );
        assert!(
            !errors.iter().any(|error| error.contains("'bash'")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_manifest_declaration_replaces_the_default_tool_of_the_same_name() {
        let source = indoc! {r#"
            app: own-bash
            environments:
              local:
                server: local
            tools:
              bash:
                release:
                  account: publisher@example.com
                  name: bash
                  version: 9.9.9
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);

        assert_eq!(
            deployed_releases(&app),
            [(
                "bash".to_string(),
                app_raw::RegistrySubject::ByCoordinates(app_raw::RegistrySubjectByCoordinates {
                    account: "publisher@example.com".to_string(),
                    name: "bash".to_string(),
                    version: "9.9.9".to_string(),
                })
            )]
        );
        assert_eq!(
            environment_filesystem_access(&app, &[]),
            [("bash".to_string(), ToolFilesystemAccess::Unset)]
        );
    }

    #[test]
    fn environment_tool_dependencies_keep_declared_sources_and_resolve_only_for_selected_builds() {
        let source = indoc! {r#"
            app: imported-tools
            environments:
              local:
                server: local
            components:
              app:provider:
                componentWasm: provider.wasm
              app:consumer:
                componentWasm: consumer.wasm
                dependencies:
                  tools: [native-tool, released-tool, imported-tool]
            tools:
              native-tool:
                component: app:provider
              released-tool:
                release:
                  account: publisher@example.com
                  name: released-tool
                  version: 1.0.0
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);
        let consumer = parse_component_name("app:consumer");
        let provider = parse_component_name("app:provider");
        let component = app.component(&consumer);
        let dependencies = &component.properties().dependencies;
        assert!(matches!(
            &dependencies[0],
            ComponentDependency::Tool {
                source: SubjectSource::Local { .. },
                ..
            }
        ));
        assert!(matches!(
            &dependencies[1],
            ComponentDependency::Tool {
                source: SubjectSource::RemoteRelease,
                ..
            }
        ));
        assert!(
            matches!(&dependencies[2], ComponentDependency::Tool { source: SubjectSource::EnvironmentTool, tool_name } if tool_name.as_str() == "imported-tool")
        );
        assert!(app.requires_environment_tool_bridge_metadata(&BTreeSet::from([consumer]), true));
        assert!(
            !app.requires_environment_tool_bridge_metadata(
                &BTreeSet::from([provider.clone()]),
                true
            )
        );
        let (wildcard, _dir) = load_app_for_env(
            &format!("{source}\nbridge:\n  rust:\n    internal:\n      tools: ['*']\n"),
            "local",
            &[],
        );
        assert!(
            wildcard.requires_environment_tool_bridge_metadata(
                &BTreeSet::from([provider.clone()]),
                true
            )
        );
        assert!(
            !wildcard.requires_environment_tool_bridge_metadata(&BTreeSet::from([provider]), false)
        );
    }

    #[test]
    fn environment_tool_metadata_demand_follows_transitive_local_dependencies() {
        let (app, _dir) = load_app_for_env(
            indoc! {r#"
                app: transitive-environment-tool
                environments:
                  local:
                    server: local
                components:
                  app:provider:
                    componentWasm: provider.wasm
                    dependencies:
                      tools:
                        - ambient-tool
                  app:consumer:
                    componentWasm: consumer.wasm
                    dependencies:
                      tools:
                        - local-tool
                tools:
                  local-tool:
                    component: app:provider
            "#},
            "local",
            &[],
        );

        assert!(app.requires_environment_tool_bridge_metadata(
            &BTreeSet::from([ComponentName("app:consumer".to_string())]),
            false
        ));
    }

    #[test]
    fn explicit_local_tool_names_are_not_environment_requests() {
        let (app, _dir) = load_app_for_env(
            indoc! {r#"
                app: local-tool-request
                environments:
                  local:
                    server: local
                components:
                  app:provider:
                    componentWasm: provider.wasm
                  app:consumer:
                    componentWasm: consumer.wasm
                    dependencies:
                      tools:
                        - component: app:provider
                          name: grep
                bridge:
                  rust:
                    internal:
                      tools: [grep]
            "#},
            "local",
            &[],
        );

        assert_eq!(
            app.known_application_tool_names(),
            BTreeSet::from(["grep".to_string()])
        );
        assert_eq!(
            app.environment_tool_bridge_requests(
                &BTreeSet::from([ComponentName("app:consumer".to_string())]),
                true,
            ),
            EnvironmentToolBridgeRequests::default()
        );
    }

    #[test]
    fn remote_release_manifest_validation_reports_invalid_references() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
            toolReleases:
              local:
                remote-tool: {}
                missing-tool: {}
            components:
              app:consumer:
                componentWasm: consumer.wasm
                dependencies:
                  tools:
                    - missing-remote-release
                    - local-tool
            tools:
              local-tool: {}
              remote-tool:
                component: app:consumer
                release:
                  account: publisher@example.com
                  name: other-tool
                  version: "1"
        "# });

        for expected in [
            "cannot publish remote tool",
            "publishes undeclared tool",
            "name-only dependency",
        ] {
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "missing {expected:?} in {errors:#?}"
            );
        }

        for expected_code in [
            "InvalidProvision",
            "MissingDeclaration",
            "InvalidDeclaration",
        ] {
            assert!(
                errors.iter().any(|error| error.contains(expected_code)),
                "missing structured issue code {expected_code:?} in {errors:#?}"
            );
        }
    }

    #[test]
    fn name_only_tool_dependency_uses_declared_local_component() {
        let source = indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
            components:
              app:provider-a:
                componentWasm: provider-a.wasm
              app:provider-b:
                componentWasm: provider-b.wasm
              app:consumer:
                componentWasm: consumer.wasm
                dependencies:
                  tools:
                    - search
            tools:
              search:
                component: app:provider-b
        "# };

        let (app, _) = load_app_for_env(source, "local", &[]);
        let component_name = parse_component_name("app:consumer");
        let component = app.component(&component_name);
        let dependencies = &component.properties().dependencies;

        assert!(matches!(
            dependencies.as_slice(),
            [ComponentDependency::Tool {
                source: SubjectSource::Local { component_name },
                tool_name,
            }] if component_name.as_str() == "app:provider-b" && tool_name.as_str() == "search"
        ));
    }

    #[test]
    fn name_only_tool_dependency_rejects_declared_self_dependency() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
            components:
              app:provider:
                componentWasm: provider.wasm
                dependencies:
                  tools:
                    - search
            tools:
              search:
                component: app:provider
        "# });

        assert!(errors.iter().any(|error| {
            error.contains("app:provider")
                && error.contains("cannot depend on its own guest bridge SDK")
        }));
    }

    #[test]
    fn remote_tool_template_rejects_component_bound_variables() {
        let source = indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
            componentTemplates:
              component-build:
                componentWasm: "{{ componentDir }}/tool.wasm"
            tools:
              remote-tool:
                release:
                  account: publisher@example.com
                  name: remote-tool
                  version: "1.0.0"
                templates: component-build
        "# };

        let (app, _) = load_app_for_env(source, "local", &[]);
        let error = format!(
            "{:#}",
            app.resolve_remote_tool_provision(&ToolName::try_from("remote-tool").unwrap())
                .unwrap_err()
        );

        for expected in ["componentDir", "component-build", "remote-tool"] {
            assert!(
                error.contains(expected),
                "missing {expected:?} in {error:?}"
            );
        }
    }

    #[test]
    fn remote_release_declaration_alias_preserves_published_identity() {
        let (app, _dir) = load_app_for_env(
            indoc! {r#"
            app: release-alias
            environments:
              local: { server: local }
            tools:
              report-west:
                release:
                  account: publisher@example.com
                  name: report
                  version: "1.0.0"
        "#},
            "local",
            &[],
        );
        let alias = ToolName::try_from("report-west").unwrap();
        let reference = app.remote_release_reference(&alias).unwrap();
        assert!(
            matches!(reference, app_raw::RegistrySubject::ByCoordinates(reference) if reference.name == "report")
        );
        assert_eq!(app.remote_release_references().next().unwrap().0, &alias);
    }

    #[test]
    fn component_dependencies_reject_malformed_shortcut() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:provider:
                componentWasm: provider.wasm

              app:main:
                componentWasm: dummy-component.wasm
                dependencies:
                  agents:
                    - ShoppingCart
        "# });

        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("Expected 'component/name'"),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[test]
    fn component_dependencies_reject_self_dependency() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm
                dependencies:
                  agents:
                    - app:main/ShoppingCart
        "# });

        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("cannot depend on its own guest bridge SDK"),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[test]
    fn component_dependencies_reject_unknown_provider_component() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm
                dependencies:
                  agents:
                    - app:missing/ShoppingCart
        "# });

        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("depends on unknown component app:missing"),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[test]
    fn component_files_reject_duplicate_target_paths() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm
                files:
                  - sourcePath: a.txt
                    targetPath: /data/shared.txt
                  - sourcePath: b.txt
                    targetPath: /data/shared.txt
        "# });

        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(
            errors[0].contains("same target path") && errors[0].contains("/data/shared.txt"),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[test]
    fn environment_unknown_component_preset_is_rejected() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: slow

            components:
              app:main:
                componentWasm: dummy-component.wasm
                presets:
                  fast:
                    env:
                      MODE: fast
        "# });

        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(
            errors[0].contains("Unknown preset") && errors[0].contains("slow"),
            "unexpected error: {}",
            errors[0]
        );
        // The available presets are listed so the user can find the right name.
        assert!(
            errors[0].contains("fast"),
            "error should list available presets: {}",
            errors[0]
        );
    }

    #[test]
    fn environment_known_component_preset_is_accepted() {
        let errors = load_app_errors(indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: fast

            components:
              app:main:
                componentWasm: dummy-component.wasm
                presets:
                  fast:
                    env:
                      MODE: fast
        "# });

        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[test]
    fn unknown_preset_selected_with_flag_is_rejected() {
        // A `--preset` value replaces the environment's list and would otherwise
        // be silently dropped during selection.
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm
                presets:
                  fast:
                    env:
                      MODE: fast
        "# };

        let errors = load_app_errors_with_selector(source, &selector("local", &["slow"]));

        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(
            errors[0].contains("Unknown preset")
                && errors[0].contains("slow")
                && errors[0].contains("--preset"),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[test]
    fn typescript_guest_bridge_mode_is_accepted() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              ts:
                internal:
                  agents: SomeAgent
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps =
            vec![app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap()];
        let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let Some(ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        }) = preload
        else {
            panic!("expected Some(ApplicationPreload)")
        };

        let (_app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            application_name,
            environments,
            local_server,
            selector("local", &[]),
            raw_apps,
        )
        .into_product();

        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    }

    #[test]
    fn scala_guest_bridge_mode_is_accepted() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              scala:
                internal:
                  agents: SomeAgent
                  outputDir: bridge/scala-guest
        "# };

        let (app, app_tmp_dir) = load_app_for_env(source, "local", &[]);

        let agent_type_name = parse_agent_type_name("SomeAgent");
        assert_eq!(
            app.bridge_sdk_dir(
                &agent_type_name,
                crate::model::language::GuestLanguage::Scala,
                BridgeMode::Guest
            ),
            app_tmp_dir
                .path()
                .join("bridge/scala-guest")
                .join(bridge_client_directory_name(
                    &agent_type_name,
                    BridgeMode::Guest
                ))
        );
    }

    #[test]
    fn typescript_guest_bridge_config_without_agents_is_accepted() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            bridge:
              ts:
                external:
                  agents: ExternalAgent
                  outputDir: bridge/ts
                internal:
                  outputDir: bridge/ts-guest
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps =
            vec![app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap()];
        let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let Some(ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        }) = preload
        else {
            panic!("expected Some(ApplicationPreload)")
        };

        let (_app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            application_name,
            environments,
            local_server,
            selector("local", &[]),
            raw_apps,
        )
        .into_product();

        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    }

    #[test]
    fn test_agent_resolution_order() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm
                config:
                  fallback: "fallback"
                  nested:
                    from_component: true
                    deep:
                      keep: "component"
                  replacedByScalar:
                    should: "be replaced"
                env:
                  KEY: fallback
                  ONLY_FALLBACK: fb

            agents:
              test-agent:
                presets:
                  app-env:local:
                    config:
                      env: "env"
                      nested:
                        from_env: true
                      replacedByScalar:
                        still: "object"
                    env:
                      KEY: env
                  custom:
                    config:
                      custom: "custom"
                      nested:
                        deep:
                          keep: "custom"
                          plus: "custom"
                      replacedByScalar: "scalar"
                config:
                  common: "common"
                  nested:
                    from_common: true
                    deep:
                      keep: "common"
                env:
                  KEY: common
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["custom"]);

        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            assert_eq!(
                agent.config().cloned(),
                Some(json!({
                    "fallback": "fallback",
                    "env": "env",
                    "custom": "custom",
                    "common": "common",
                    "nested": {
                        "from_component": true,
                        "from_env": true,
                        "from_common": true,
                        "deep": {
                            "keep": "custom",
                            "plus": "custom"
                        }
                    },
                    "replacedByScalar": "scalar"
                }))
            );

            assert_eq!(agent.env().get("KEY").cloned(), Some("env".to_string()));
            assert_eq!(
                agent.env().get("ONLY_FALLBACK").cloned(),
                Some("fb".to_string())
            );

            assert_eq!(agent.applied_layers().len(), 4);
        });
    }

    #[test]
    fn test_agent_resolution_order_is_common_env_custom() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            components:
              app:main:
                componentWasm: dummy-component.wasm
                config:
                  level: component
                env:
                  KEY: component

            agents:
              test-agent:
                config:
                  level: common
                  commonOnly: true
                env:
                  KEY: common
                  COMMON_ONLY: common
                presets:
                  app-env:local:
                    config:
                      level: env
                      envOnly: true
                    env:
                      KEY: env
                      ENV_ONLY: env
                  debug:
                    config:
                      level: custom
                      customOnly: true
                    env:
                      KEY: custom
                      CUSTOM_ONLY: custom
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            assert_eq!(
                agent.config().cloned(),
                Some(json!({
                    "level": "custom",
                    "commonOnly": true,
                    "envOnly": true,
                    "customOnly": true
                }))
            );
            assert_eq!(agent.env().get("KEY").cloned(), Some("custom".to_string()));
            assert_eq!(
                agent.env().get("COMMON_ONLY").cloned(),
                Some("common".to_string())
            );
            assert_eq!(
                agent.env().get("ENV_ONLY").cloned(),
                Some("env".to_string())
            );
            assert_eq!(
                agent.env().get("CUSTOM_ONLY").cloned(),
                Some("custom".to_string())
            );
            assert_eq!(
                agent_applied_layers_trace(agent),
                vec![
                    "component:app:main".to_string(),
                    "agent:test-agent:common".to_string(),
                    "agent:test-agent:environment-presets[app-env:local]".to_string(),
                    "agent:test-agent:custom-presets[debug]".to_string(),
                ]
            );
        });
    }

    /// The layers that can set `initialCard` for the agent `test-agent` of `app:main`, from the
    /// least to the most specific.
    const INITIAL_CARD_LEVELS: [&str; 6] = [
        "component-template",
        "component",
        "component-preset",
        "agent-template",
        "agent",
        "agent-preset",
    ];

    fn initial_card_of_level(level: &str) -> app_raw::ManifestInitialCard {
        app_raw::ManifestInitialCard {
            lower_bound: app_raw::ManifestInitialCardBound {
                positive: vec![format!("env(?agent) @ ?agent : read : FROM_{level}")],
                negative: vec![],
            },
            upper_bound: app_raw::ManifestInitialCardBound::default(),
        }
    }

    /// A manifest where each layer in `levels_with_card` sets an `initialCard` that names the
    /// layer. Every layer also sets `config`, so that no layer is empty.
    fn initial_card_cascade_manifest(levels_with_card: &[&str]) -> String {
        let layer = |level: &str| {
            let card = if levels_with_card.contains(&level) {
                format!(
                    r#"initialCard: {{ lowerBound: {{ positive: ["env(?agent) @ ?agent : read : FROM_{level}"] }} }}"#
                )
            } else {
                String::new()
            };
            format!("config: {{ from: {level} }}\n{card}")
        };
        let indented = |level: &str, indent: usize| {
            layer(level)
                .lines()
                .map(|line| format!("{}{line}", " ".repeat(indent)))
                .join("\n")
        };
        format!(
            "app: hello-app\n\
             environments:\n  local:\n    server: local\n    componentPresets: debug\n\
             componentTemplates:\n  component-template:\n{}\n  agent-template:\n{}\n\
             components:\n  app:main:\n    templates: component-template\n    componentWasm: dummy-component.wasm\n{}\n    presets:\n      debug:\n{}\n\
             agents:\n  test-agent:\n    templates: agent-template\n{}\n    presets:\n      debug:\n{}\n",
            indented("component-template", 4),
            indented("agent-template", 4),
            indented("component", 4),
            indented("component-preset", 8),
            indented("agent", 4),
            indented("agent-preset", 8),
        )
    }

    /// The card that `app:main` and `test-agent` resolve to.
    fn resolved_initial_cards(
        levels_with_card: &[&str],
    ) -> (
        Option<app_raw::ManifestInitialCard>,
        Option<app_raw::ManifestInitialCard>,
    ) {
        let (app, _app_tmp_dir) = load_app_for_env(
            &initial_card_cascade_manifest(levels_with_card),
            "local",
            &["debug"],
        );
        let component_name = parse_component_name("app:main");
        let component_card = app.component(&component_name).initial_card().cloned();
        let agent_card = with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            agent.initial_card().cloned()
        });
        (component_card, agent_card)
    }

    #[test]
    fn test_initial_card_of_the_most_specific_layer_replaces_the_inherited_card() {
        for (index, level) in INITIAL_CARD_LEVELS.iter().enumerate() {
            let (component_card, agent_card) =
                resolved_initial_cards(&INITIAL_CARD_LEVELS[..=index]);
            let component_level = INITIAL_CARD_LEVELS[index.min(2)];

            assert_eq!(
                agent_card,
                Some(initial_card_of_level(level)),
                "the agent card set on {level} must replace the cards of the layers above it"
            );
            assert_eq!(
                component_card,
                Some(initial_card_of_level(component_level)),
                "the component must have the card of {component_level}"
            );
        }
    }

    #[test]
    fn test_initial_card_set_on_one_layer_reaches_the_agent() {
        for (index, level) in INITIAL_CARD_LEVELS.iter().enumerate() {
            let (component_card, agent_card) = resolved_initial_cards(&[level]);

            assert_eq!(
                agent_card,
                Some(initial_card_of_level(level)),
                "a card set only on {level} must reach the agent"
            );
            assert_eq!(
                component_card,
                (index <= 2).then(|| initial_card_of_level(level)),
                "a card set only on {level} reaches the component only from a component layer"
            );
        }
    }

    #[test]
    fn test_initial_card_is_absent_when_no_layer_sets_it() {
        assert_eq!(resolved_initial_cards(&[]), (None, None));
    }

    #[test]
    fn test_initial_card_trace_names_the_layer_that_set_the_card() {
        let expected_agent_layers = [
            (
                AgentLayerId::Component(parse_component_name("app:main")),
                None,
            ),
            (
                AgentLayerId::Component(parse_component_name("app:main")),
                None,
            ),
            (
                AgentLayerId::Component(parse_component_name("app:main")),
                None,
            ),
            (
                AgentLayerId::AgentTemplate(
                    parse_agent_type_name("test-agent"),
                    "agent-template".to_string(),
                ),
                None,
            ),
            (
                AgentLayerId::AgentCommon(parse_agent_type_name("test-agent")),
                None,
            ),
            (
                AgentLayerId::AgentCustomPresets(parse_agent_type_name("test-agent")),
                Some("debug".to_string()),
            ),
        ];
        let expected_component_layers = [
            (
                ComponentLayerId::TemplateCommon("component-template".to_string()),
                None,
            ),
            (
                ComponentLayerId::ComponentCommon(parse_component_name("app:main")),
                None,
            ),
            (
                ComponentLayerId::ComponentCustomPresets(parse_component_name("app:main")),
                Some("debug".to_string()),
            ),
        ];

        for (index, level) in INITIAL_CARD_LEVELS.iter().enumerate() {
            let (app, _app_tmp_dir) = load_app_for_env(
                &initial_card_cascade_manifest(&[level]),
                "local",
                &["debug"],
            );

            let agent_overrides = with_resolved_agent(&app, "app:main", "test-agent", |agent| {
                agent
                    .layer_properties()
                    .with_compacted_traces()
                    .initial_card
                    .trace()
                    .iter()
                    .map(|elem| match elem {
                        OptionalPropertyTraceElem::Override { id, selection, .. } => {
                            (id.clone(), selection.clone())
                        }
                        OptionalPropertyTraceElem::Skip { .. } => unreachable!(),
                    })
                    .collect::<Vec<_>>()
            });
            assert_eq!(
                agent_overrides,
                vec![expected_agent_layers[index].clone()],
                "agent trace of a card set on {level}"
            );

            let component_name = parse_component_name("app:main");
            let component_overrides = app
                .component(&component_name)
                .layer_properties()
                .with_compacted_traces()
                .initial_card
                .trace()
                .iter()
                .map(|elem| match elem {
                    OptionalPropertyTraceElem::Override { id, selection, .. } => {
                        (id.clone(), selection.clone())
                    }
                    OptionalPropertyTraceElem::Skip { .. } => unreachable!(),
                })
                .collect::<Vec<_>>();
            assert_eq!(
                component_overrides,
                expected_component_layers
                    .get(index)
                    .cloned()
                    .into_iter()
                    .collect::<Vec<_>>(),
                "component trace of a card set on {level}"
            );
        }
    }

    #[test]
    fn test_agent_custom_preset_falls_back_to_default() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm
                # 'missing' is a known preset name (so selecting it is valid), but
                # test-agent below does not define it, exercising the fallback.
                presets:
                  missing:
                    componentWasm: dummy-component.wasm

            agents:
              test-agent:
                config:
                  source: common
                presets:
                  default-custom:
                    default: true
                    config:
                      selected: default-custom
                  another-custom:
                    config:
                      selected: another-custom
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["missing"]);

        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            assert_eq!(
                agent.config().cloned(),
                Some(json!({
                    "source": "common",
                    "selected": "default-custom"
                }))
            );
            assert_eq!(
                agent_applied_layers_trace(agent),
                vec![
                    "component:app:main".to_string(),
                    "agent:test-agent:common".to_string(),
                    "agent:test-agent:custom-presets[default-custom]".to_string(),
                ]
            );
        });
    }

    #[test]
    fn test_agent_environment_preset_selected_by_environment_name() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
              cloud:
                server: cloud

            components:
              app:main:
                componentWasm: dummy-component.wasm

            agents:
              test-agent:
                config:
                  source: common
                presets:
                  app-env:local:
                    config:
                      envPreset: local
                  app-env:cloud:
                    config:
                      envPreset: cloud
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "cloud", &[]);

        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            assert_eq!(
                agent.config().cloned(),
                Some(json!({
                    "source": "common",
                    "envPreset": "cloud"
                }))
            );
            assert_eq!(
                agent_applied_layers_trace(agent),
                vec![
                    "component:app:main".to_string(),
                    "agent:test-agent:common".to_string(),
                    "agent:test-agent:environment-presets[app-env:cloud]".to_string(),
                ]
            );
        });
    }

    #[test]
    fn test_agent_custom_template_single_is_applied() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            componentTemplates:
              template-for-agent:
                config:
                  source: template-common
                  templateCommonOnly: true
                presets:
                  app-env:local:
                    config:
                      source: template-env
                      templateEnvOnly: true
                  debug:
                    config:
                      source: template-custom
                      templateCustomOnly: true

            components:
              app:main:
                componentWasm: dummy-component.wasm

            agents:
              test-agent:
                templates: template-for-agent
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            assert_eq!(
                agent.config().cloned(),
                Some(json!({
                    "source": "template-custom",
                    "templateCommonOnly": true,
                    "templateEnvOnly": true,
                    "templateCustomOnly": true
                }))
            );
            assert_eq!(
                agent_applied_layers_trace(agent),
                vec![
                    "component:app:main".to_string(),
                    "agent:test-agent:template:template-for-agent".to_string(),
                    "agent:test-agent:common".to_string(),
                ]
            );
        });
    }

    #[test]
    fn test_agent_custom_template_multiple_are_applied_in_order() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
                componentPresets: debug

            componentTemplates:
              template-a:
                config:
                  from: template-a-common
                  fromACommon: true
                presets:
                  app-env:local:
                    config:
                      from: template-a-env
                      fromAEnv: true
                  debug:
                    config:
                      from: template-a-custom
                      fromACustom: true
              template-b:
                config:
                  from: template-b-common
                  fromBCommon: true
                presets:
                  app-env:local:
                    config:
                      from: template-b-env
                      fromBEnv: true
                  debug:
                    config:
                      from: template-b-custom
                      fromBCustom: true

            components:
              app:main:
                componentWasm: dummy-component.wasm

            agents:
              test-agent:
                templates: [template-a, template-b]
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["debug"]);

        with_resolved_agent(&app, "app:main", "test-agent", |agent| {
            assert_eq!(
                agent.config().cloned(),
                Some(json!({
                    "from": "template-b-custom",
                    "fromACommon": true,
                    "fromAEnv": true,
                    "fromACustom": true,
                    "fromBCommon": true,
                    "fromBEnv": true,
                    "fromBCustom": true
                }))
            );
            assert_eq!(
                agent_applied_layers_trace(agent),
                vec![
                    "component:app:main".to_string(),
                    "agent:test-agent:template:template-a".to_string(),
                    "agent:test-agent:template:template-b".to_string(),
                    "agent:test-agent:common".to_string(),
                ]
            );
        });
    }

    #[test]
    fn component_tool_lists_are_replaced_per_agent_without_policy() {
        let source = indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
                componentPresets: narrowed
            componentTemplates:
              defaults:
                tools: [search]
                presets:
                  narrowed:
                    tools: [search, extra]
            components:
              app:main:
                templates: defaults
                componentWasm: dummy-component.wasm
                tools: [extra]
            agents:
              first:
                tools: [search]
              second:
                tools: []
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &["narrowed"]);
        let component_name = ComponentName("app:main".to_string());
        let component = app.component(&component_name);
        let baseline = component.layer_properties().tool_bindings.value();
        assert_eq!(baseline.len(), 1);
        assert!(baseline.contains_key("extra"));

        with_resolved_agent(&app, "app:main", "first", |agent| {
            let bindings = agent.tool_bindings();
            assert_eq!(bindings.len(), 1);
            assert!(bindings["search"].parameters.is_empty());
            assert!(bindings["search"].secret_keys_readable.is_empty());
        });
        with_resolved_agent(&app, "app:main", "second", |agent| {
            assert!(agent.tool_bindings().is_empty());
        });
    }

    #[test]
    fn initial_tool_defaults_are_inherited_only_until_a_list_replaces_them() {
        for (environment_tools, component_tools, expected_component) in [
            ("", "", vec!["bash"]),
            ("tools: { defaults: [] }", "", vec![]),
            ("tools: { defaults: [] }", "tools: [bash]", vec!["bash"]),
            ("tools: { defaults: [bash] }", "tools: []", vec![]),
            ("", "tools: [search]", vec!["search"]),
        ] {
            let source = format!(
                "app: defaults-app\nenvironments:\n  local:\n    server: local\n    {environment_tools}\ncomponents:\n  app:main:\n    componentWasm: main.wasm\n    {component_tools}\nagents:\n  inherited: {{}}\n  empty:\n    tools: []\n  selected:\n    tools: [search]\n"
            );
            let (app, _dir) = load_app_for_env(&source, "local", &[]);
            let component_name = parse_component_name("app:main");
            assert_eq!(
                app.component(&component_name)
                    .layer_properties()
                    .tool_bindings
                    .value()
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                expected_component,
            );
            with_resolved_agent(&app, "app:main", "inherited", |agent| {
                assert_eq!(
                    agent
                        .tool_bindings()
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                    expected_component
                );
            });
            with_resolved_agent(&app, "app:main", "empty", |agent| {
                assert!(agent.tool_bindings().is_empty())
            });
            with_resolved_agent(&app, "app:main", "selected", |agent| {
                assert_eq!(
                    agent
                        .tool_bindings()
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                    vec!["search"]
                );
            });
            assert!(app.tool_declarations().is_empty());
            assert_eq!(app.default_tool_release_references().count(), 0);
        }
    }

    #[test]
    fn declaration_policy_and_initial_card_follow_environment_and_custom_presets() {
        let source = indoc! {r#"
            app: declaration-app
            environments:
              local:
                server: local
            components:
              app:main:
                componentWasm: main.wasm
                config: { component: true }
            tools:
              search:
                component: app:main
                tool: guest-search
                parameters: { root: /base, depth: 1 }
                config: { declaration: true }
                initialCard:
                  lowerBound:
                    positive: ["env(?agent) @ ?agent : read : BASE"]
                presets:
                  app-env:local:
                    parameters: { depth: 2 }
                    config: { environment: true }
                  narrowed:
                    parametersMergeMode: replace
                    parameters: { selected: true }
                    config: { custom: true }
                    initialCard:
                      lowerBound:
                        positive: ["env(?agent) @ ?agent : read : CUSTOM"]
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &["narrowed"]);
        let name = ToolName::try_from("search").unwrap();
        let binding = app.resolve_tool_binding(&name).unwrap();
        assert_eq!(
            binding.parameters,
            IndexMap::<String, serde_json::Value>::from_iter([("selected".into(), json!(true))])
        );
        let provision = app
            .resolve_tool_provision(&name, &parse_component_name("app:main"))
            .unwrap();
        assert_eq!(
            provision.properties.config,
            Some(
                json!({"component": true, "declaration": true, "environment": true, "custom": true})
            )
        );
        assert_eq!(
            provision
                .properties
                .initial_card
                .as_ref()
                .unwrap()
                .lower_bound
                .positive,
            vec!["env(?agent) @ ?agent : read : CUSTOM"]
        );
        let implicit = ToolName::try_from("implicit").unwrap();
        assert!(
            app.resolve_tool_binding(&implicit)
                .unwrap()
                .parameters
                .is_empty()
        );
        assert_eq!(
            app.resolve_tool_provision(&implicit, &parse_component_name("app:main"))
                .unwrap()
                .properties
                .config,
            None
        );
        assert!(app.resolve_remote_tool_provision(&implicit).is_err());
    }

    #[test]
    fn tool_declaration_materializes_inherited_and_replacement_initial_cards() {
        let source = indoc! {r#"
            app: declaration-app
            environments:
              local:
                server: local
            components:
              app:provider:
                componentWasm: provider.wasm
                initialCard:
                  lowerBound:
                    positive: ["network() @ * : connect : inherited.example.com:443"]
            tools:
              inherited:
                component: app:provider
              empty:
                component: app:provider
                initialCard: {}
              replaced:
                component: app:provider
                initialCard:
                  lowerBound:
                    positive: ["network() @ * : connect : replacement.example.com:443"]
        "#};
        let (app, _dir) = load_app_for_env(source, "local", &[]);
        for (name, expected) in [
            ("inherited", Some("inherited.example.com")),
            ("empty", None),
            ("replaced", Some("replacement.example.com")),
        ] {
            let name = ToolName::try_from(name).unwrap();
            let provision = app
                .resolve_tool_provision(&name, &parse_component_name("app:provider"))
                .unwrap();
            let permissions = crate::model::component::tool_initial_permission_from_manifest_card(
                provision.properties.initial_card.as_ref(),
                &golem_common::model::card::ToolPermissionMonomorphizationContext {
                    account: "consumer@example.com".into(),
                    application: golem_common::model::application::ApplicationName(
                        "consumer".into(),
                    ),
                    environment: golem_common::model::environment::EnvironmentName("local".into()),
                    tool_name: name,
                },
            )
            .unwrap();
            let grants = &permissions.lower_bound.positive;
            match expected {
                Some(host) => {
                    assert_eq!(grants.len(), 1);
                    assert!(grants[0].render().unwrap().contains(host));
                }
                None => assert!(grants.is_empty()),
            }
        }
    }

    #[test]
    fn agent_template_lists_replace_component_lists_including_empty() {
        let source = indoc! { r#"
            app: hello-app
            environments:
              local:
                server: local
            componentTemplates:
              remove-default:
                tools: [other]
              clear-defaults:
                tools: []
              narrow:
                tools: [search]
            components:
              app:main:
                componentWasm: dummy-component.wasm
                tools: [search, other]
            agents:
              removing:
                templates: remove-default
              clearing:
                templates: clear-defaults
              narrowing:
                templates: narrow
        "# };
        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
        with_resolved_agent(&app, "app:main", "removing", |agent| {
            assert!(!agent.tool_bindings().contains_key("search"));
            assert!(agent.tool_bindings().contains_key("other"));
        });
        with_resolved_agent(&app, "app:main", "clearing", |agent| {
            assert!(agent.tool_bindings().is_empty());
        });
        with_resolved_agent(&app, "app:main", "narrowing", |agent| {
            let binding = &agent.tool_bindings()["search"];
            assert!(binding.parameters.is_empty());
            assert!(binding.secret_keys_readable.is_empty());
            assert!(!agent.tool_bindings().contains_key("other"));
        });
    }

    #[test]
    fn test_agent_resolution_fails_on_unknown_template() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            components:
              app:main:
                componentWasm: dummy-component.wasm

            agents:
              test-agent:
                templates: missing-template
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

        let err = resolve_agents_for(&app, "app:main", "test-agent").unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("missing-template"),
            "error should mention missing template: {message}"
        );
        assert!(
            message.contains("test-agent"),
            "error should mention agent name: {message}"
        );
    }

    #[test]
    fn test_agent_resolution_fails_on_duplicate_template_layer() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            componentTemplates:
              shared-template:
                config:
                  source: template

            components:
              app:main:
                componentWasm: dummy-component.wasm

            agents:
              test-agent:
                templates: [shared-template, shared-template]
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

        let err = resolve_agents_for(&app, "app:main", "test-agent").unwrap_err();
        let message = strip_ansi_escapes::strip_str(format!("{err:#}"));
        assert!(
            message.contains(
                "Template shared-template is inherited by agent test-agent through multiple paths"
            ),
            "error should mention the duplicate template: {message}"
        );
    }

    #[test]
    fn deployment_subdomains_resolve_for_local_and_cloud() {
        let source = indoc! { r#"
            app: hello-app

            localServer:
              customRequestPort: 9016
              mcpPort: 9017

            environments:
              local:
                server: local
              implicit:
                default: true
              cloud:
                server: cloud

            httpApi:
              deployments:
                local:
                  - subdomain: hello-api
                implicit:
                  - subdomain: implicit-api
                cloud:
                  - subdomain: hello-api

            mcp:
              deployments:
                local:
                  - subdomain: hello-mcp
                    agents:
                      Echo: {}
                implicit:
                  - subdomain: implicit-mcp
                    agents:
                      Echo: {}
                cloud:
                  - subdomain: hello-mcp
                    agents:
                      Echo: {}
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

        assert!(
            app.http_api_deployments(&EnvironmentName("local".to_string()))
                .unwrap()
                .contains_key(&Domain("hello-api.localhost:9016".to_string()))
        );
        assert!(
            app.http_api_deployments(&EnvironmentName("cloud".to_string()))
                .unwrap()
                .contains_key(&Domain("hello-api.apps.golem.cloud".to_string()))
        );
        assert!(
            app.http_api_deployments(&EnvironmentName("implicit".to_string()))
                .unwrap()
                .contains_key(&Domain("implicit-api.localhost:9016".to_string()))
        );
        assert!(
            app.mcp_deployments(&EnvironmentName("local".to_string()))
                .unwrap()
                .contains_key(&Domain("hello-mcp.localhost:9017".to_string()))
        );
        assert!(
            app.mcp_deployments(&EnvironmentName("cloud".to_string()))
                .unwrap()
                .contains_key(&Domain("hello-mcp.mcps.golem.cloud".to_string()))
        );
        assert!(
            app.mcp_deployments(&EnvironmentName("implicit".to_string()))
                .unwrap()
                .contains_key(&Domain("implicit-mcp.localhost:9017".to_string()))
        );
    }

    #[test]
    fn http_api_schemes_resolve_from_environment_and_allow_overrides() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
              implicit: {}
              cloud:
                server: cloud
              custom:
                server:
                  url: https://management.example.com
                  workerUrl: https://workers.example.com
                  auth:
                    staticToken: token

            httpApi:
              deployments:
                local:
                  - domain: local.example.com
                  - domain: secure-local.example.com
                    scheme: https
                implicit:
                  - domain: implicit.example.com
                cloud:
                  - domain: cloud.example.com
                  - domain: insecure-cloud.example.com
                    scheme: http
                custom:
                  - domain: custom.example.com
                    scheme: http
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
        let scheme = |environment: &str, domain: &str| {
            app.http_api_deployments(&EnvironmentName(environment.to_string()))
                .unwrap()
                .get(&Domain(domain.to_string()))
                .unwrap()
                .value
                .scheme
        };

        assert_eq!(
            scheme("local", "local.example.com"),
            HttpApiDeploymentScheme::Http
        );
        assert_eq!(
            scheme("implicit", "implicit.example.com"),
            HttpApiDeploymentScheme::Http
        );
        assert_eq!(
            scheme("cloud", "cloud.example.com"),
            HttpApiDeploymentScheme::Https
        );
        assert_eq!(
            scheme("local", "secure-local.example.com"),
            HttpApiDeploymentScheme::Https
        );
        assert_eq!(
            scheme("cloud", "insecure-cloud.example.com"),
            HttpApiDeploymentScheme::Http
        );
        assert_eq!(
            scheme("custom", "custom.example.com"),
            HttpApiDeploymentScheme::Http
        );
    }

    #[test]
    fn deployment_domains_keep_full_domains_unchanged() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - domain: api.example.com

            mcp:
              deployments:
                local:
                  - domain: mcp.example.com
                    agents:
                      Echo: {}
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

        assert!(
            app.http_api_deployments(&EnvironmentName("local".to_string()))
                .unwrap()
                .contains_key(&Domain("api.example.com".to_string()))
        );
        assert!(
            app.mcp_deployments(&EnvironmentName("local".to_string()))
                .unwrap()
                .contains_key(&Domain("mcp.example.com".to_string()))
        );
    }

    #[test]
    fn deployment_domains_must_be_canonical() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - domain: API.example.com

            mcp:
              deployments:
                local:
                  - domain: mcp.example.com.
                    agents:
                      Echo: {}
        "# };

        let errors = load_app_errors(source);

        assert_eq!(errors.len(), 2, "\n{}", errors.join("\n\n"));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("API.example.com") && error.contains("api.example.com")),
            "\n{}",
            errors.join("\n\n")
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("mcp.example.com.")),
            "\n{}",
            errors.join("\n\n")
        );
    }

    #[test]
    fn a_domain_cannot_hold_both_an_http_api_and_an_mcp_deployment() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - domain: shared.example.com

            mcp:
              deployments:
                local:
                  - domain: shared.example.com
                    agents:
                      Echo: {}
        "# };

        let errors = load_app_errors(source);

        assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
        assert!(
            errors[0].contains("shared.example.com")
                && errors[0].contains("both an HTTP API deployment and an MCP deployment"),
            "{}",
            errors[0]
        );
    }

    #[test]
    fn an_agent_type_cannot_be_deployed_to_multiple_http_api_domains_in_one_environment() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - domain: app.example.com
                    agents:
                      Echo: {}
                      Other: {}
                  - domain: sandbox.example.com
                    agents:
                      Echo: {}
        "# };

        let errors = load_app_errors(source);

        assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
        assert!(
            errors[0].contains("Echo")
                && errors[0].contains("local")
                && errors[0].contains("app.example.com")
                && errors[0].contains("sandbox.example.com")
                && errors[0].contains("one domain per environment"),
            "{}",
            errors[0]
        );
    }

    #[test]
    fn deployments_for_the_same_domain_are_merged() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - subdomain: app
                    agents:
                      First: {}
                  - domain: app.localhost:9006
                    agents:
                      Second: {}
                      First: {}

            mcp:
              deployments:
                local:
                  - subdomain: tools
                    agents:
                      First: {}
                  - subdomain: tools
                    agents:
                      Second: {}
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);
        let local = EnvironmentName("local".to_string());

        let http_api = app.http_api_deployments(&local).unwrap();
        assert_eq!(http_api.len(), 1);
        let agents = &http_api[&Domain("app.localhost:9006".to_string())]
            .value
            .agents;
        assert_eq!(
            agents
                .keys()
                .map(|agent| agent.0.as_str())
                .collect::<Vec<_>>(),
            vec!["First", "Second"]
        );

        let mcp = app.mcp_deployments(&local).unwrap();
        assert_eq!(mcp.len(), 1);
        let agents = &mcp[&Domain("tools.localhost:9007".to_string())]
            .value
            .agents;
        assert_eq!(
            agents
                .keys()
                .map(|agent| agent.0.as_str())
                .collect::<Vec<_>>(),
            vec!["First", "Second"]
        );
    }

    #[test]
    fn deployments_for_the_same_domain_must_not_conflict() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - domain: app.example.com
                    agents:
                      First:
                        testSessionHeaderName: X-Test-Auth
                  - domain: app.example.com
                    agents:
                      First: {}
                  - domain: other.example.com
                  - domain: other.example.com
                    webhookUrl: /hooks
        "# };

        let errors = load_app_errors(source);

        assert_eq!(errors.len(), 2, "\n{}", errors.join("\n\n"));
        assert!(
            errors.iter().any(|error| error.contains("First")
                && error.contains("app.example.com")
                && error.contains("different options")),
            "\n{}",
            errors.join("\n\n")
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("other.example.com")
                    && error.contains("different scheme, webhookUrl or openapiEndpoint")),
            "\n{}",
            errors.join("\n\n")
        );
    }

    #[test]
    fn an_agent_type_can_be_deployed_to_one_http_api_domain_in_each_environment() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local
              staging:
                server: local

            httpApi:
              deployments:
                local:
                  - domain: app.example.com
                    agents:
                      Echo: {}
                staging:
                  - domain: staging.example.com
                    agents:
                      Echo: {}
        "# };

        let errors = load_app_errors(source);

        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
    }

    #[test]
    fn deployment_subdomains_use_default_local_ports_without_local_server() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - subdomain: hello-api

            mcp:
              deployments:
                local:
                  - subdomain: hello-mcp
                    agents:
                      Echo: {}
        "# };

        let (app, _app_tmp_dir) = load_app_for_env(source, "local", &[]);

        assert!(
            app.http_api_deployments(&EnvironmentName("local".to_string()))
                .unwrap()
                .contains_key(&Domain("hello-api.localhost:9006".to_string()))
        );
        assert!(
            app.mcp_deployments(&EnvironmentName("local".to_string()))
                .unwrap()
                .contains_key(&Domain("hello-mcp.localhost:9007".to_string()))
        );
    }

    #[test]
    fn local_server_rejects_zero_manifest_ports() {
        let source = indoc! { r#"
            app: hello-app

            localServer:
              routerPort: 0
              customRequestPort: 0
              mcpPort: 0
              portsFile: .golem/ports.json

            environments:
              local:
                server: local
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
                .expect("raw manifest should parse"),
        ];

        let (app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(app_name_and_envs.is_none());
        assert_eq!(errors.len(), 3, "\n{}", errors.join("\n\n"));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("localServer.routerPort")
                    && error.contains("--router-port 0")),
            "\n{}",
            errors.join("\n\n")
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("localServer.customRequestPort")
                    && error.contains("--custom-request-port 0")),
            "\n{}",
            errors.join("\n\n")
        );
        assert!(
            errors.iter().any(
                |error| error.contains("localServer.mcpPort") && error.contains("--mcp-port 0")
            ),
            "\n{}",
            errors.join("\n\n")
        );
    }

    #[test]
    fn local_server_rejects_non_ipv4_router_addr() {
        let source = indoc! { r#"
            app: hello-app

            localServer:
              routerAddr: localhost

            environments:
              local:
                server: local
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
                .expect("raw manifest should parse"),
        ];

        let (app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(app_name_and_envs.is_none());
        assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
        assert!(
            errors[0].contains("localServer.routerAddr") && errors[0].contains("localhost"),
            "\n{}",
            errors[0]
        );
    }

    #[test]
    fn local_server_accepts_ipv4_router_addr() {
        let source = indoc! { r#"
            app: hello-app

            localServer:
              routerAddr: 0.0.0.0
              routerPort: 9881

            environments:
              local:
                server: local
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
                .expect("raw manifest should parse"),
        ];

        let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        let preload = preload.expect("manifest should preload");
        let local_server = preload.local_server.expect("localServer should be present");
        assert_eq!(local_server.value.router_addr.as_deref(), Some("0.0.0.0"));
    }

    #[test]
    fn deployment_subdomains_reject_invalid_values() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - subdomain: hello.api
                  - subdomain: Hello
                  - subdomain: http://hello
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
                .expect("raw manifest should parse"),
        ];

        let (app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let Some(ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        }) = app_name_and_envs
        else {
            panic!("expected Some(ApplicationPreload)")
        };

        let (_app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            application_name,
            environments,
            local_server,
            selector("local", &[]),
            raw_apps,
        )
        .into_product();

        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert_eq!(errors.len(), 3, "\n{}", errors.join("\n\n"));
        assert!(
            errors
                .iter()
                .all(|error| error.contains("Invalid deployment subdomain"))
        );
    }

    #[test]
    fn deployment_subdomains_reject_custom_server_environments() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              custom:
                server:
                  url: http://localhost:9881
                  workerUrl: http://localhost:9881
                  allowInsecure: true
                  auth:
                    staticToken: token

            httpApi:
              deployments:
                custom:
                  - subdomain: hello-api
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
                .expect("raw manifest should parse"),
        ];

        let (app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let Some(ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        }) = app_name_and_envs
        else {
            panic!("expected Some(ApplicationPreload)")
        };

        let (_app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            application_name,
            environments,
            local_server,
            selector("custom", &[]),
            raw_apps,
        )
        .into_product();

        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
        assert!(
            errors[0].contains("Cannot use HTTP API deployment subdomain"),
            "\n{}",
            errors.join("\n\n")
        );
    }

    #[test]
    fn http_api_deployment_requires_explicit_scheme_for_custom_server() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              custom:
                server:
                  url: https://management.example.com
                  workerUrl: https://workers.example.com
                  auth:
                    staticToken: token

            httpApi:
              deployments:
                custom:
                  - domain: api.example.com
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
                .expect("raw manifest should parse"),
        ];
        let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let preload = preload.expect("manifest should preload");

        let (_app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            preload.application_name,
            preload.environments,
            preload.local_server,
            selector("custom", &[]),
            raw_apps,
        )
        .into_product();

        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert_eq!(errors.len(), 1, "\n{}", errors.join("\n\n"));
        assert!(errors[0].contains("must define an explicit"));
        assert!(errors[0].contains("not inferred from the custom server management URL"));
    }

    #[test]
    fn deployment_entries_require_exactly_one_domain_field() {
        let source = indoc! { r#"
            app: hello-app

            environments:
              local:
                server: local

            httpApi:
              deployments:
                local:
                  - domain: api.example.com
                    subdomain: hello-api
                  - agents: {}
        "# };

        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();
        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path)
                .expect("raw manifest should parse"),
        ];

        let (app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let Some(ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        }) = app_name_and_envs
        else {
            panic!("expected Some(ApplicationPreload)")
        };

        let (_app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            application_name,
            environments,
            local_server,
            selector("local", &[]),
            raw_apps,
        )
        .into_product();

        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert_eq!(errors.len(), 2, "\n{}", errors.join("\n\n"));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("cannot define both"))
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("must define either"))
        );
    }

    fn component_applied_layers_trace(component: &crate::model::app::Component<'_>) -> Vec<String> {
        component
            .applied_layers()
            .iter()
            .map(|(id, selection)| match selection {
                Some(selection) => format!("{}[{selection}]", id.name()),
                None => id.name().to_string(),
            })
            .collect()
    }

    fn agent_applied_layers_trace(agent: crate::model::app::Agent<'_>) -> Vec<String> {
        agent
            .applied_layers()
            .iter()
            .map(|(id, selection)| match selection {
                Some(selection) => format!("{}[{selection}]", id.name()),
                None => id.name(),
            })
            .collect()
    }

    fn selector(environment: &str, presets: &[&str]) -> ComponentPresetSelector {
        ComponentPresetSelector {
            environment: environment.parse().unwrap(),
            presets: presets
                .iter()
                .map(|preset| preset.parse().unwrap())
                .collect(),
        }
    }

    fn parse_component_name(name: &str) -> ComponentName {
        name.parse().unwrap()
    }

    fn parse_agent_type_name(name: &str) -> AgentTypeName {
        name.parse().unwrap()
    }

    fn load_app_for_env(
        source: &str,
        environment: &str,
        presets: &[&str],
    ) -> (Application, TempDir) {
        load_app(source, &selector(environment, presets))
    }

    fn load_app_errors(source: &str) -> Vec<String> {
        load_app_errors_with_selector(source, &selector("local", &[]))
    }

    fn load_app_errors_with_selector(
        source: &str,
        selector: &ComponentPresetSelector,
    ) -> Vec<String> {
        let tmp_dir = tempfile::tempdir().unwrap();

        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();

        let raw_app = app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap();
        let raw_apps = vec![raw_app];

        let (app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let Some(ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        }) = app_name_and_envs
        else {
            panic!("expected Some(ApplicationPreload)")
        };

        let (_app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            application_name,
            environments,
            local_server,
            selector.clone(),
            raw_apps,
        )
        .into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        errors
            .into_iter()
            .map(strip_ansi_escapes::strip_str)
            .collect()
    }

    fn with_resolved_agent<T>(
        app: &Application,
        component_name_str: &str,
        agent_type_name_str: &str,
        test_fn: impl FnOnce(crate::model::app::Agent<'_>) -> T,
    ) -> T {
        let agent_type_name = parse_agent_type_name(agent_type_name_str);
        let resolved_agents = resolve_agents_for(app, component_name_str, agent_type_name_str)
            .unwrap_or_else(|err| {
                panic!("Failed to resolve test agent '{agent_type_name_str}': {err}")
            });
        let agent = resolved_agents.agent(&agent_type_name).unwrap();
        test_fn(agent)
    }

    fn resolve_agents_for(
        app: &Application,
        component_name_str: &str,
        agent_type_name_str: &str,
    ) -> anyhow::Result<crate::model::app::Agents> {
        let component_name = parse_component_name(component_name_str);
        let agent_type_name = parse_agent_type_name(agent_type_name_str);
        let mapping = BTreeMap::from([(agent_type_name, component_name)]);
        app.resolve_agents(&mapping)
    }

    fn load_app(source: &str, selector: &ComponentPresetSelector) -> (Application, TempDir) {
        let tmp_dir = tempfile::tempdir().unwrap();

        let golem_yaml_path = tmp_dir.path().join("golem.yaml");
        fs::write(&golem_yaml_path, source).unwrap();

        let raw_app = app_raw::ApplicationWithSource::from_yaml_file(&golem_yaml_path).unwrap();
        let raw_apps = vec![raw_app];

        let (app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        let Some(ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        }) = app_name_and_envs
        else {
            panic!("expected Some(ApplicationPreload)")
        };

        let (app, warns, errors) = Application::from_raw_apps(
            std::env::current_dir().unwrap(),
            application_name,
            environments,
            local_server,
            selector.clone(),
            raw_apps,
        )
        .into_product();
        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert!(errors.is_empty(), "\n{}", errors.join("\n\n"));
        (app.unwrap(), tmp_dir)
    }

    fn assert_preload_rejects_duplicate_sources(declaration: &str, entity: &str) {
        for included_name in ["a.yaml", "z.yaml"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("golem.yaml");
            let included = dir.path().join(included_name);
            fs::write(
                &root,
                "app: primary\nenvironments:\n  local:\n    server: local\n",
            )
            .unwrap();
            fs::write(&included, declaration).unwrap();
            let sources = BTreeSet::from([root.clone(), included.clone()]);
            let raw_apps = sources
                .iter()
                .map(|source| app_raw::ApplicationWithSource::from_yaml_file(source).unwrap())
                .collect::<Vec<_>>();
            let (preload, warnings, errors) =
                Application::preload_from_raw_apps(&raw_apps).into_product();
            assert!(preload.is_none(), "Duplicate {entity} was accepted");
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(errors.len(), 1, "{errors:?}");
            for expected in [
                entity,
                "multiple sources",
                root.to_str().unwrap(),
                included.to_str().unwrap(),
            ] {
                assert!(errors[0].contains(expected), "{errors:?}");
            }
        }
    }

    #[test]
    fn preload_rejects_duplicate_app_sources_in_either_filename_order() {
        assert_preload_rejects_duplicate_sources("app: shadow\n", "app");
    }

    #[test]
    fn preload_rejects_duplicate_environment_sources_in_either_filename_order() {
        assert_preload_rejects_duplicate_sources(
            "environments:\n  local:\n    server: cloud\n",
            "Environment",
        );
    }

    #[test]
    fn preload_merges_distinct_environment_sources_in_either_filename_order() {
        for included_name in ["a.yaml", "z.yaml"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("golem.yaml");
            let included = dir.path().join(included_name);
            fs::write(
                &root,
                "app: primary\nenvironments:\n  local:\n    server: local\n",
            )
            .unwrap();
            fs::write(&included, "environments:\n  remote:\n    server: cloud\n").unwrap();
            let raw_apps = BTreeSet::from([root, included])
                .iter()
                .map(|source| app_raw::ApplicationWithSource::from_yaml_file(source).unwrap())
                .collect::<Vec<_>>();
            let (preload, warnings, errors) =
                Application::preload_from_raw_apps(&raw_apps).into_product();
            assert!(warnings.is_empty(), "{warnings:?}");
            assert!(errors.is_empty(), "{errors:?}");
            let preload = preload.unwrap();
            assert_eq!(preload.application_name.value.0, "primary");
            assert_eq!(
                preload
                    .environments
                    .keys()
                    .map(|name| name.0.as_str())
                    .collect::<Vec<_>>(),
                ["local", "remote"]
            );
        }
    }

    #[test]
    fn local_server_is_singleton_across_manifest_sources() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let root = tmp_dir.path().join("golem.yaml");
        let included = tmp_dir.path().join("included.yaml");

        fs::write(
            &root,
            indoc! {r#"
                app: test-app
                localServer:
                  routerPort: 9882
                environments:
                  local:
                    server: local
            "#},
        )
        .unwrap();
        fs::write(
            &included,
            indoc! {r#"
                localServer:
                  routerPort: 9883
            "#},
        )
        .unwrap();

        let raw_apps = vec![
            app_raw::ApplicationWithSource::from_yaml_file(&root).unwrap(),
            app_raw::ApplicationWithSource::from_yaml_file(&included).unwrap(),
        ];

        let (_app_name_and_envs, warns, errors) =
            Application::preload_from_raw_apps(&raw_apps).into_product();

        assert!(warns.is_empty(), "\n{}", warns.join("\n\n"));
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("localServer"),
            "unexpected error: {}",
            errors[0]
        );
    }

    #[test]
    fn includes_loader_is_lenient_to_unknown_top_level_fields() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let golem_yaml_path = tmp_dir.path().join("golem.yaml");

        fs::write(
            &golem_yaml_path,
            indoc! {r#"
                manifestVersion: 2.0.0
                includes:
                  - ./shared/*.yaml
                futureMigrationHints:
                  message: planned
            "#},
        )
        .unwrap();

        assert_eq!(
            includes_from_yaml_file(&golem_yaml_path),
            vec!["./shared/*.yaml".to_string()]
        );
    }

    #[test]
    fn test_moonbit_build_package_path() {
        fn package_path(component_name: &str, component_dir_rel: &str) -> Option<String> {
            let app_root_dir = PathBuf::from("app-root");
            let component_dir = component_dir_rel
                .split('/')
                .filter(|segment| !segment.is_empty())
                .fold(app_root_dir.clone(), |dir, segment| dir.join(segment));

            ComponentLayerApplyContext::new(
                Some(&ApplicationName("myapp".to_string())),
                Some(ComponentName::try_from(component_name).unwrap()),
                Some(fs::path_to_str(&app_root_dir).unwrap().to_string()),
                Some(
                    fs::path_to_str(&app_root_dir.join("golem-temp"))
                        .unwrap()
                        .to_string(),
                ),
                Some(fs::path_to_str(&component_dir).unwrap().to_string()),
                None,
            )
            .template_context()
            .get_attr("moonbitBuildPackagePath")
            .unwrap()
            .as_str()
            .map(str::to_string)
        }

        // Root-level package: moon names the artifact after the module.
        assert_eq!(
            package_path("other-ns:moonbit-main", ""),
            Some("myapp.wasm".to_string())
        );

        // Sub-package: moon names the artifact after the last directory segment,
        // so a single-segment directory repeats it...
        assert_eq!(
            package_path("app-root:moonbit-main", "moonbit-main"),
            Some("moonbit-main/moonbit-main.wasm".to_string())
        );

        // ...but a nested directory must not.
        assert_eq!(
            package_path("app-root:second", "nested/second"),
            Some("nested/second/second.wasm".to_string())
        );
        assert_eq!(
            package_path("app-root:third", "a/b/c/third"),
            Some("a/b/c/third/third.wasm".to_string())
        );
    }
}

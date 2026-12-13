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

use super::ResourceDefinitionCreation;
use super::ResourceName;
use super::{
    DefaultTool, ToolEntityPath, ToolName, ToolValidationCode, ToolValidationIssue,
    ToolValidationPhase, add_tool_issues, multiple_template_paths_error,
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
use golem_common::model::tool::{BUILTIN_TOOL_OWNER_ACCOUNT_EMAIL, DEFAULT_TOOLS};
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
            UniqueSourceCheckedEntityKey::Include => "include".log_color_highlight().to_string(),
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
            UniqueSourceCheckedEntityKey::Version => "version".log_color_highlight().to_string(),
        }
    }
}

fn resolve_http_api_domain(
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

    components: BTreeMap<ComponentName, WithSource<(ComponentProperties, ResolvedComponentLayers)>>,
    agents: BTreeMap<AgentTypeName, WithSource<app_raw::Agent>>,
    tool_declarations: BTreeMap<ToolName, WithSource<app_raw::ToolDeclaration>>,
    default_tools: BTreeMap<ToolName, DefaultTool>,
    tool_middleware_declarations:
        BTreeMap<ToolMiddlewareName, WithSource<app_raw::ToolMiddlewareDeclaration>>,
    tool_releases: BTreeMap<EnvironmentName, WithSource<IndexMap<String, app_raw::PublishTool>>>,
    tool_middleware_releases:
        BTreeMap<EnvironmentName, WithSource<IndexMap<String, app_raw::PublishTool>>>,

    http_api_deployments:
        BTreeMap<EnvironmentName, BTreeMap<Domain, WithSource<HttpApiDeploymentDeployProperties>>>,

    mcp_deployments:
        BTreeMap<EnvironmentName, BTreeMap<Domain, WithSource<McpDeploymentDeployProperties>>>,
    mcp_imports: BTreeMap<EnvironmentName, WithSource<Vec<app_raw::McpImport>>>,

    config_catalogs: BTreeMap<EnvironmentName, ConfigCatalogSources>,

    bridge_sdks: WithSource<BridgeSdks>,

    agent_secret_defaults: BTreeMap<EnvironmentName, WithSource<app_raw::JsonObject>>,

    retry_policy_defaults:
        BTreeMap<EnvironmentName, BTreeMap<String, WithSource<DeploymentRetryPolicyDefault>>>,

    resource_definition_defaults:
        BTreeMap<EnvironmentName, BTreeMap<ResourceName, WithSource<ResourceDefinitionCreation>>>,

    all_sources: BTreeSet<PathBuf>,
    environment_sources: BTreeMap<EnvironmentName, PathBuf>,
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
            component_preset_selector: component_presets,
            application_name,
            all_sources: builder.all_sources,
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

        if builder.default_environment_names.len() > 1 {
            validation.add_error(format!(
                "Only one environment can be marked as default! Environments marked as default: {}",
                builder
                    .default_environment_names
                    .iter()
                    .map(|pn| pn.0.log_color_highlight())
                    .join(", ")
            ));
        } else if builder.default_environment_names.is_empty() {
            match builder.environments.len() {
                0 => {
                    validation.add_error("At least one environment has to be defined!".to_string());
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

    /// Declares the default tools as releases of the built-in tool owner and gives each an
    /// environment-level binding that limits no config key and no secret, unless the selected
    /// environment turns them off. A tool that the manifest declares is never replaced.
    fn add_default_tools(&mut self, selected_environment: &EnvironmentName) {
        let Some(environment) = self.environments.get(selected_environment) else {
            return;
        };
        let environment_tools = environment.tools.as_ref();
        let default_tools = super::selected_default_tools(
            environment_tools.and_then(|tools| tools.defaults.as_ref()),
            DEFAULT_TOOLS,
        );
        let source = self
            .environment_sources
            .get(selected_environment)
            .cloned()
            .unwrap_or_default();
        for default_tool in default_tools {
            let tool_name = ToolName::try_from(default_tool.name)
                .expect("default tool names are valid tool names");
            if self.tool_declarations.contains_key(&tool_name) {
                continue;
            }
            // A binding without scopes reads the config keys and secrets that its agent
            // reads.
            let mut environment_binding =
                super::ToolBindingState::from_binding(app_raw::ToolBinding {
                    filesystem_access: Some(default_tool.filesystem_access),
                    ..Default::default()
                });
            if let Some(binding) =
                environment_tools.and_then(|tools| tools.bindings.get(default_tool.name))
            {
                environment_binding.apply(binding.clone());
            }
            self.default_tools.insert(
                tool_name,
                DefaultTool {
                    declaration: WithSource::new(
                        source.clone(),
                        app_raw::ToolDeclaration {
                            release: Some(app_raw::RegistrySubject::ByCoordinates(
                                app_raw::RegistrySubjectByCoordinates {
                                    account: BUILTIN_TOOL_OWNER_ACCOUNT_EMAIL.to_string(),
                                    name: default_tool.name.to_string(),
                                    version: default_tool.version.to_string(),
                                },
                            )),
                            ..Default::default()
                        },
                    ),
                    environment_binding,
                },
            );
        }
    }

    fn add_entity_source(&mut self, key: UniqueSourceCheckedEntityKey, source: &Path) -> bool {
        let sources = self.entity_sources.entry(key).or_default();
        let is_first = sources.is_empty();
        sources.push(source.to_path_buf());
        is_first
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
                self.all_sources.insert(app.source.clone());
                if let Some(root) = app.development_root {
                    self.development_roots.insert(app.source.clone(), root);
                }

                for environment_name in app.application.environments.keys() {
                    if let Ok(environment_name) = environment_name.parse::<EnvironmentName>() {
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
                                owner_component: v.owner_component,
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
                        .add_entity_source(UniqueSourceCheckedEntityKey::Bridge, app_source_dir)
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
                        id: ComponentLayerId::ComponentEnvironmentPresets(component_name.clone()),
                        parents: vec![ComponentLayerId::ComponentCommon(component_name.clone())],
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
            for installation in tools.middleware.iter().chain(
                tools
                    .bindings
                    .values()
                    .flat_map(|binding| binding.middleware.iter().flatten()),
            ) {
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
                    format!("Local tool declaration references unknown component {component_name}"),
                ));
            }

            if let Some(release) = &declaration.value.release {
                if let app_raw::RegistrySubject::ByCoordinates(reference) = release
                    && reference.name != tool_name.as_str()
                {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::DeclarationDiscoveryIdentity,
                        ToolValidationCode::InvalidName,
                        ToolEntityPath::tool(tool_name, "tools.release.name"),
                        Some(declaration.source.clone()),
                        format!(
                            "Remote tool declaration references published tool {}, but the declaration key must match the published tool name",
                            reference.name
                        ),
                    ));
                }
                if let Err(error) = release.to_release_reference() {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::DeclarationDiscoveryIdentity,
                        ToolValidationCode::InvalidDeclaration,
                        ToolEntityPath::tool(tool_name, "tools.release"),
                        Some(declaration.source.clone()),
                        format!("Invalid release reference: {error}"),
                    ));
                }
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
                            format!("Environment {environment_name} cannot publish remote tool"),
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

        let component_dir_str = match fs::path_to_str(&component_dir).map(|path| path.to_string()) {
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
            Ok(component_layer_properties) => {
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
                    &source,
                    dir,
                    component_dir,
                    &component_layer_properties.properties,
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
fn check_not_empty(validation: &mut ValidationBuilder, property_name: &str, value: &str) -> bool {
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

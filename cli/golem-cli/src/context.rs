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

use crate::app::context::ApplicationContext;
use crate::app::template::AppTemplateRepo;
use crate::client::{GolemClients, new_raw_reqwest_client, wait_for_server_startup};
use crate::command::GolemCliGlobalFlags;
use crate::command::shared_args::PostDeployArgs;
use crate::command_handler::interactive::InteractiveHandler;
use crate::config::{
    ApplicationEnvironmentConfigId, AuthenticationConfig, AuthenticationConfigWithSource,
    AuthenticationSource, Config, NamedProfile,
};
use crate::config::{ClientConfig, ProfileName, resolved_builtin_local_url};
use crate::error::{ContextInitHintError, HintError, NonSuccessfulExit, ProfileMissing};
use crate::log::{LogColorize, LogOutput, Output, log_action, set_log_output};
use crate::model::app::{
    ApplicationConfig, ApplicationPreload, ApplicationSourceMode, ComponentPresetName,
    ComponentPresetSelector, ResolvedLocalServer, WithSource,
};
use crate::model::app_raw::{
    AppVersionSource, BuiltinServer, CustomServerAuth, DeploymentOptions, Environment, Marker,
    Server,
};
use crate::model::cli_config::server::ToFormattedServerContext;
use crate::model::environment::{
    EnvironmentReference, ResolvedEnvironmentIdentity, SelectedManifestEnvironment,
};
use crate::model::format::Format;
use crate::model::masking::MaskingConfig;
use crate::model::plugin::PluginGrantKey;
use crate::model::repl::ReplLanguage;
use anyhow::{anyhow, bail};
use colored::control::SHOULD_COLORIZE;
use golem_client::model::EnvironmentPluginGrantWithDetails;
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationName;
use golem_common::model::auth::TokenSecret;
use golem_common::model::component::{ComponentDto, ComponentId, ComponentRevision};
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::http_api_deployment::{
    HttpApiDeployment, HttpApiDeploymentId, HttpApiDeploymentRevision,
};
use golem_service_support::cache::{BackgroundEvictionMode, Cache, FullCacheEvictionMode};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{Level, debug, enabled};
use url::Url;

#[derive(Debug, Clone)]
pub(crate) enum GlobalEnvironmentSelector {
    Environment(EnvironmentReference),
    Local,
    Cloud,
}

// Context is responsible for storing the CLI state,
// but NOT responsible for producing CLI output (except for context selection logging), those should be part of the CommandHandler(s)
pub struct Context {
    // Readonly
    config_dir: PathBuf,
    format: Format,
    help_mode: bool,
    post_deploy_args: PostDeployArgs,
    profile: NamedProfile,
    explicit_profile_name: Option<ProfileName>,
    environment_reference: Option<EnvironmentReference>,
    global_environment_selector: Option<GlobalEnvironmentSelector>,
    pinned_environment: Option<ResolvedEnvironmentIdentity>,
    manifest_environment: Option<SelectedManifestEnvironment>,
    manifest_environment_deployment_options: Option<DeploymentOptions>,
    manifest_version_source: Option<AppVersionSource>,
    manifest_local_server: Option<ResolvedLocalServer>,
    app_context_config: Option<ApplicationContextConfig>,
    /// How the global flags select the manifests: the root manifest, the search for it, or none.
    manifest_discovery: ApplicationSourceMode,
    /// The directory that the manifest search at start began in, when it found the manifests.
    /// Reloads and tool calls search again from it.
    manifest_search_dir: Option<PathBuf>,
    http_batch_size: u64,
    http_parallelism: usize,
    agent_stream_ping_interval: Duration,
    auth_token_override: Option<String>,
    server_config: ResolvedServerConfig,
    yes: bool,
    show_secrets: bool,
    dev_mode: bool,
    server_no_limit_change: bool,
    should_colorize: bool,
    cancellation: Cancellation,

    file_download_client: reqwest::Client,

    // Lazy initialized
    golem_clients: tokio::sync::OnceCell<GolemClients>,
    selected_context_logging: std::sync::OnceLock<()>,
    application_root_manifest: Option<PathBuf>,

    // Directly mutable
    app_context_state: tokio::sync::RwLock<ApplicationContextState>,
    caches: Caches,
}

/// The cancellation of a command: the MCP client cancels its tool call. A cancelled command is
/// dropped at once, so it starts no more work, unless it holds a [`CancellationCleanup`]: then it
/// ends the remote work that it holds, such as the streams of an invocation, and returns.
#[derive(Clone, Default)]
pub struct Cancellation {
    token: CancellationToken,
    cleanups: Arc<AtomicUsize>,
}

impl Cancellation {
    pub fn new(token: CancellationToken) -> Self {
        Self {
            token,
            cleanups: Arc::default(),
        }
    }

    pub fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// Marks, while the hold lives, that the command ends its remote work itself when it is
    /// cancelled, and that it starts no new work after the cancellation.
    pub fn hold_cleanup(&self) -> CancellationCleanup {
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        CancellationCleanup(self.cleanups.clone())
    }

    pub fn has_cleanup(&self) -> bool {
        self.cleanups.load(Ordering::SeqCst) > 0
    }
}

pub struct CancellationCleanup(Arc<AtomicUsize>);

impl Drop for CancellationCleanup {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Context {
    pub async fn new(
        global_flags: GolemCliGlobalFlags,
        log_output_for_help: Option<Output>,
        mut app_source_mode: ApplicationSourceMode,
    ) -> anyhow::Result<Self> {
        if let ApplicationSourceMode::ByRootManifest(path) = &mut app_source_mode {
            *path = crate::fs::absolute_lexical_path(path)?;
        }
        if matches!(
            global_flags.environment,
            Some(EnvironmentReference::Environment { .. })
        ) && (global_flags.local || global_flags.cloud)
        {
            bail!(ContextInitHintError::CannotUseShortEnvRefWithLocalOrCloudFlags);
        }

        let global_environment_selector = {
            if let Some(environment) = &global_flags.environment {
                Some(GlobalEnvironmentSelector::Environment(environment.clone()))
            } else if global_flags.local {
                Some(GlobalEnvironmentSelector::Local)
            } else if global_flags.cloud {
                Some(GlobalEnvironmentSelector::Cloud)
            } else {
                None
            }
        };
        let (environment_reference, env_ref_can_be_builtin_profile) =
            match &global_environment_selector {
                Some(GlobalEnvironmentSelector::Environment(environment)) => {
                    (Some(environment.clone()), false)
                }
                Some(GlobalEnvironmentSelector::Local) => (
                    Some(EnvironmentReference::Environment {
                        environment_name: EnvironmentName("local".to_string()),
                    }),
                    true,
                ),
                Some(GlobalEnvironmentSelector::Cloud) => (
                    Some(EnvironmentReference::Environment {
                        environment_name: EnvironmentName("cloud".to_string()),
                    }),
                    true,
                ),
                None => (None, false),
            };

        let cancellation = Cancellation::default();
        let application_root_manifest =
            application_root_manifest(&app_source_mode, &crate::fs::current_dir_lexical()?);
        let manifest_discovery = app_source_mode.clone();
        if log_output_for_help.is_none() {
            ApplicationContext::plan_and_apply_manifest_upgrades_before_load(
                app_source_mode.clone(),
                global_flags.yes,
                &crate::fs::current_dir_lexical()?,
                application_root_manifest.as_deref().and_then(Path::parent),
                cancellation.token(),
            )
            .await?;
        }
        let preloaded_app = ApplicationContext::preload_application(
            app_source_mode,
            &crate::fs::current_dir_lexical()?,
            global_flags.dev_mode,
            application_root_manifest.as_deref().and_then(Path::parent),
            cancellation.token(),
        )
        .await?;

        if preloaded_app.loaded_with_warnings
            && log_output_for_help.is_none()
            && !InteractiveHandler::confirm_manifest_profile_warning(global_flags.yes)?
        {
            bail!(NonSuccessfulExit);
        }

        let app_source_mode = preloaded_app.source_mode;
        let manifest_search_dir = match &app_source_mode {
            ApplicationSourceMode::Preloaded(loaded) => Some(loaded.calling_working_dir.clone()),
            _ => None,
        };
        let manifest_local_server = preloaded_app.resolved_local_server;
        let application_preload = preloaded_app.application_preload;

        let manifest_environment: Option<SelectedManifestEnvironment> = match &environment_reference
        {
            Some(environment_reference) => {
                match environment_reference {
                    EnvironmentReference::Environment { environment_name } => {
                        match &application_preload {
                            Some(ApplicationPreload {
                                application_name,
                                environments,
                                ..
                            }) => match environments.get(environment_name) {
                                Some(environment) => Some(SelectedManifestEnvironment {
                                    application_name: application_name.value.clone(),
                                    environment_name: environment_name.clone(),
                                    environment: environment.clone(),
                                }),
                                None => {
                                    bail!(ContextInitHintError::EnvironmentNotFound {
                                        requested_environment_name: environment_name.clone(),
                                        manifest_environment_names: environments
                                            .keys()
                                            .cloned()
                                            .collect(),
                                    })
                                }
                            },
                            None => {
                                if env_ref_can_be_builtin_profile {
                                    None
                                } else {
                                    bail!(ContextInitHintError::CannotSelectEnvironmentWithoutManifest {
                                        requested_environment_name: environment_name.clone()
                                    })
                                }
                            }
                        }
                    }
                    EnvironmentReference::ApplicationEnvironment { .. } => None,
                    EnvironmentReference::AccountApplicationEnvironment { .. } => None,
                }
            }
            None => match &application_preload {
                Some(ApplicationPreload {
                    application_name,
                    environments,
                    ..
                }) => environments
                    .iter()
                    .find(|(_, env)| env.default == Some(Marker))
                    .map(
                        |(environment_name, environment)| SelectedManifestEnvironment {
                            application_name: application_name.value.clone(),
                            environment_name: environment_name.clone(),
                            environment: environment.clone(),
                        },
                    ),
                None => None,
            },
        };

        let manifest_environment_deployment_options = manifest_environment.as_ref().map(|env| {
            let is_local = env.environment_name.0 == "local";
            match env.environment.deployment.as_ref() {
                Some(options) if is_local => options
                    .clone()
                    .with_defaults_from(DeploymentOptions::new_local()),
                Some(options) => options.clone(),
                None if is_local => DeploymentOptions::new_local(),
                None => DeploymentOptions::new_cloud(),
            }
        });

        let manifest_version_source = {
            let env_override = manifest_environment
                .as_ref()
                .and_then(|env| env.environment.version.clone());
            let app_default = application_preload
                .as_ref()
                .and_then(|preload| preload.version.as_ref().map(|ws| ws.value.clone()));
            match (env_override, app_default) {
                (Some(env), root) => Some(env.resolve_over(root).map_err(|err| anyhow!(err))?),
                (None, Some(app)) => Some(app),
                (None, None) => None,
            }
        };

        let use_cloud_profile_for_env = manifest_environment
            .as_ref()
            .map(|env| {
                matches!(
                    &env.environment.server,
                    Some(Server::Builtin(BuiltinServer::Cloud))
                )
            })
            .unwrap_or_default();

        let (profile, explicit_profile_name) =
            Self::load_profile(&global_flags, use_cloud_profile_for_env)?;

        let mut yes = global_flags.yes;
        let mut post_deploy_args = PostDeployArgs::none();
        if let Some(selected_manifest_environment) = &manifest_environment
            && let Some(cli) = selected_manifest_environment.environment.cli.as_ref()
        {
            if cli.auto_confirm == Some(Marker) {
                yes = true;
            }

            if cli.redeploy_agents == Some(Marker) {
                post_deploy_args.redeploy_agents = true;
            }

            if cli.reset == Some(Marker) {
                post_deploy_args.reset = true;
            }
        }

        let format = global_flags
            .format
            .or(manifest_environment
                .as_ref()
                .and_then(|env| env.environment.cli.as_ref())
                .and_then(|cli| cli.format))
            .unwrap_or(profile.profile.config.default_format);

        let log_output = log_output_for_help.unwrap_or_else(|| {
            if enabled!(Level::ERROR) {
                match format {
                    Format::Json
                    | Format::PrettyJson
                    | Format::Yaml
                    | Format::PrettyYaml
                    | Format::Toon => Output::Stderr,
                    Format::Text => Output::Stdout,
                }
            } else {
                Output::BufferedUntilErr
            }
        });

        set_log_output(log_output);

        let server_config = ResolvedServerConfig::new(
            manifest_environment.as_ref(),
            &profile,
            manifest_local_server.as_ref(),
        )?;
        let file_download_client =
            new_raw_reqwest_client(&server_config.client_config.file_download_http_client_config)?;

        let app_context_config = manifest_environment.as_ref().zip(application_preload).map(
            |(selected_environment, application_preload)| {
                ApplicationContextConfig::new(
                    &global_flags,
                    application_preload,
                    ComponentPresetSelector {
                        environment: selected_environment.environment_name.clone(),
                        presets: {
                            if global_flags.preset.is_empty() {
                                selected_environment
                                    .environment
                                    .component_presets
                                    .clone()
                                    .into_vec()
                                    .into_iter()
                                    .map(ComponentPresetName)
                                    .collect::<Vec<_>>()
                            } else {
                                global_flags.preset.clone()
                            }
                        },
                    },
                    server_config.builtin_local_url.clone(),
                )
            },
        );

        Ok(Self {
            config_dir: global_flags.config_dir(),
            format,
            help_mode: log_output_for_help.is_some(),
            post_deploy_args,
            profile,
            explicit_profile_name,
            app_context_config,
            http_batch_size: global_flags.http_batch_size(),
            http_parallelism: global_flags.http_parallelism(),
            agent_stream_ping_interval: global_flags.agent_stream_ping_interval(),
            auth_token_override: global_flags.auth_token,
            environment_reference,
            global_environment_selector,
            pinned_environment: None,
            manifest_environment,
            manifest_environment_deployment_options,
            manifest_version_source,
            manifest_local_server,
            yes,
            dev_mode: global_flags.dev_mode,
            show_secrets: global_flags.show_secrets,
            server_no_limit_change: global_flags.server_no_limit_change,
            should_colorize: SHOULD_COLORIZE.should_colorize(),
            server_config,
            golem_clients: tokio::sync::OnceCell::new(),
            file_download_client,
            selected_context_logging: std::sync::OnceLock::new(),
            application_root_manifest,
            app_context_state: tokio::sync::RwLock::new(ApplicationContextState::new(
                yes,
                SHOULD_COLORIZE.should_colorize(),
                app_source_mode,
            )),
            manifest_discovery,
            manifest_search_dir,
            caches: Caches::new(),
            cancellation,
        })
    }

    /// The context of one tool call of `golem mcp serve`, made from the server's context: the
    /// same profile, server, manifest selection and settings, without a new selection of the
    /// profile or the manifest environment. Only the profile's login token and the manifests are
    /// read again: the token from the config, so that a login in a terminal applies to the next
    /// call, and the manifests from the same root and directory as at start, so that a call
    /// selects the components that the manifests have now. The application, its environments and
    /// their deployment settings stay as at start. It works only in
    /// `environment`, the server's environment. It confirms a command only when the call
    /// confirms, so neither `--yes` nor the manifest's `cli.autoConfirm` confirms a command. The
    /// questions about the manifest itself keep the answer that the server got at start.
    /// `cancellation` is the call's: the client cancels it.
    pub async fn for_tool_call(
        &self,
        confirmed: bool,
        environment: ResolvedEnvironmentIdentity,
        cancellation: Cancellation,
    ) -> anyhow::Result<Self> {
        let mut profile = self.profile.clone();
        // The built-in profiles are always in the config; a custom one can be gone.
        let Some(stored) = Config::get_profile(&self.config_dir, &profile.name)? else {
            bail!(ProfileMissing {
                profile: profile.name,
            });
        };
        profile.profile.auth = stored.profile.auth;
        let app_source_mode = match &self.manifest_search_dir {
            Some(search_dir) => {
                ApplicationContext::preload_application(
                    self.manifest_discovery.clone(),
                    search_dir,
                    self.dev_mode,
                    self.application_root_manifest
                        .as_deref()
                        .and_then(Path::parent),
                    cancellation.token(),
                )
                .await?
                .source_mode
            }
            None => ApplicationSourceMode::None,
        };
        Ok(Self {
            config_dir: self.config_dir.clone(),
            format: self.format,
            help_mode: self.help_mode,
            post_deploy_args: self.post_deploy_args.clone(),
            profile,
            explicit_profile_name: self.explicit_profile_name.clone(),
            environment_reference: self.environment_reference.clone(),
            global_environment_selector: self.global_environment_selector.clone(),
            pinned_environment: Some(environment),
            manifest_environment: self.manifest_environment.clone(),
            manifest_environment_deployment_options: self
                .manifest_environment_deployment_options
                .clone(),
            manifest_version_source: self.manifest_version_source.clone(),
            manifest_local_server: self.manifest_local_server.clone(),
            app_context_config: self.app_context_config.clone(),
            manifest_discovery: self.manifest_discovery.clone(),
            manifest_search_dir: self.manifest_search_dir.clone(),
            http_batch_size: self.http_batch_size,
            http_parallelism: self.http_parallelism,
            agent_stream_ping_interval: self.agent_stream_ping_interval,
            auth_token_override: self.auth_token_override.clone(),
            server_config: self.server_config.clone(),
            yes: confirmed,
            show_secrets: self.show_secrets,
            dev_mode: self.dev_mode,
            server_no_limit_change: self.server_no_limit_change,
            should_colorize: self.should_colorize,
            file_download_client: self.file_download_client.clone(),
            golem_clients: tokio::sync::OnceCell::new(),
            selected_context_logging: std::sync::OnceLock::new(),
            application_root_manifest: self.application_root_manifest.clone(),
            app_context_state: tokio::sync::RwLock::new(ApplicationContextState::new(
                self.yes,
                self.should_colorize,
                app_source_mode,
            )),
            caches: Caches::new(),
            cancellation,
        })
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub(crate) fn application_root_manifest(&self) -> Option<&Path> {
        self.application_root_manifest.as_deref()
    }

    pub(crate) fn has_application_context(&self) -> bool {
        self.app_context_config.is_some()
    }

    pub(crate) async fn lock_application_for_writes(
        &self,
    ) -> anyhow::Result<Option<std::fs::File>> {
        let Some(root) = self.application_root_manifest().and_then(Path::parent) else {
            return Ok(None);
        };
        Ok(Some(
            ApplicationContext::lock_application_for_writes_for(root, self.cancellation.token())
                .await?,
        ))
    }

    pub async fn reload_application(&self) -> anyhow::Result<()> {
        let Some(config) = &self.app_context_config else {
            return Ok(());
        };
        let mut state = self.app_context_state.write().await;
        let selected = match &state.app_context {
            Some(Ok(Some(app_ctx))) => app_ctx.selected_component_names().clone(),
            _ => Default::default(),
        };
        let search_dir = self
            .manifest_search_dir
            .as_deref()
            .expect("Missing manifest search directory");
        let expected_root = self
            .application_root_manifest
            .as_deref()
            .and_then(Path::parent);
        ApplicationContext::plan_and_apply_manifest_upgrades_before_load(
            self.manifest_discovery.clone(),
            state.yes,
            search_dir,
            expected_root,
            self.cancellation.token(),
        )
        .await?;
        let preloaded = ApplicationContext::preload_application(
            self.manifest_discovery.clone(),
            search_dir,
            config.dev_mode,
            expected_root,
            self.cancellation.token(),
        )
        .await?;
        anyhow::ensure!(
            preloaded.application_preload.is_some(),
            "Application manifest disappeared during project preparation"
        );
        state.app_source_mode = Some(preloaded.source_mode);
        state.app_context = None;
        state.init(&Some(config.clone()), &self.config_dir).await?;
        if !selected.is_empty() {
            state.some_or_err_mut()?.select_components(
                &crate::model::app::ApplicationComponentSelectMode::Explicit(
                    selected.into_iter().collect(),
                ),
            )?;
        }
        Ok(())
    }

    pub async fn repl_history_file(&self, language: ReplLanguage) -> anyhow::Result<PathBuf> {
        let app_ctx = self.app_context_lock().await;
        let history_file = match app_ctx.opt()? {
            Some(app_ctx) => app_ctx
                .application()
                .repl_history_file(language)
                .to_path_buf(),
            None => self
                .config_dir
                .join(format!(".{}_repl_history", language.id())),
        };
        debug!(
            history_file = %history_file.display(),
            "Selected {language} REPL history file"
        );
        Ok(history_file)
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn yes(&self) -> bool {
        self.yes
    }

    /// Cancelled when the result of the command is no longer wanted: the MCP client cancelled
    /// the tool call. A command that holds work on the server, such as a streaming invocation,
    /// ends it as on Ctrl+C.
    pub fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    pub fn dev_mode(&self) -> bool {
        self.dev_mode
    }

    pub fn masking_config(&self) -> MaskingConfig {
        MaskingConfig::new(self.show_secrets)
    }

    pub fn deploy_args(&self) -> &PostDeployArgs {
        &self.post_deploy_args
    }

    pub fn server_no_limit_change(&self) -> bool {
        self.server_no_limit_change
    }

    pub fn should_colorize(&self) -> bool {
        self.should_colorize
    }

    pub async fn silence_app_context_init(&self) {
        let mut state = self.app_context_state.write().await;
        state.silent_init = true;
    }

    pub fn environment_reference(&self) -> Option<&EnvironmentReference> {
        self.log_context_selection_once();
        self.environment_reference.as_ref()
    }

    pub(crate) fn global_environment_selector(&self) -> Option<&GlobalEnvironmentSelector> {
        self.global_environment_selector.as_ref()
    }

    /// The only environment that commands may work in, when the process is bound to one, as
    /// `golem mcp serve` is.
    pub fn pinned_environment(&self) -> Option<&ResolvedEnvironmentIdentity> {
        self.pinned_environment.as_ref()
    }

    pub fn explicit_profile_name(&self) -> Option<&ProfileName> {
        self.explicit_profile_name.as_ref()
    }

    pub fn manifest_environment(&self) -> Option<&SelectedManifestEnvironment> {
        self.log_context_selection_once();
        self.manifest_environment.as_ref()
    }

    pub fn manifest_environment_deployment_options(&self) -> Option<&DeploymentOptions> {
        self.log_context_selection_once();
        self.manifest_environment_deployment_options.as_ref()
    }

    pub fn manifest_version_source(&self) -> Option<&AppVersionSource> {
        self.log_context_selection_once();
        self.manifest_version_source.as_ref()
    }

    pub fn manifest_local_server(&self) -> Option<&ResolvedLocalServer> {
        self.manifest_local_server.as_ref()
    }

    /// Whether the loaded application manifest has an environment on the built-in local server
    /// (an unset `server` means the built-in local server), i.e. an environment `golem server
    /// run` serves. Independent of the selected environment.
    pub fn manifest_has_builtin_local_environment(&self) -> bool {
        self.app_context_config
            .as_ref()
            .map(|config| {
                config.environments.values().any(|environment| {
                    matches!(
                        environment.server,
                        None | Some(Server::Builtin(BuiltinServer::Local))
                    )
                })
            })
            .unwrap_or(false)
    }

    pub fn caches(&self) -> &Caches {
        &self.caches
    }

    pub fn http_batch_size(&self) -> u64 {
        self.http_batch_size
    }

    pub fn http_parallelism(&self) -> usize {
        self.http_parallelism
    }

    pub fn agent_stream_ping_interval(&self) -> Duration {
        self.agent_stream_ping_interval
    }

    pub async fn golem_clients(&self) -> anyhow::Result<&GolemClients> {
        self.golem_clients
            .get_or_try_init(|| async {
                if self.targets_builtin_local_server() {
                    let client = new_raw_reqwest_client(
                        &self.server_config.client_config.service_http_client_config,
                    )?;
                    wait_for_server_startup(
                        &client,
                        &self.server_config.client_config.registry_url,
                    )
                    .await?;
                }

                let clients = GolemClients::new(
                    &self.server_config.client_config,
                    self.auth_token_override.clone(),
                    &self.auth_config()?,
                    self.config_dir(),
                )
                .await?;

                Ok(clients)
            })
            .await
    }

    /// Whether the selected environment or profile uses the built-in local server, the one
    /// `golem server run` serves.
    fn targets_builtin_local_server(&self) -> bool {
        match self.manifest_environment() {
            Some(env) => matches!(
                env.environment.server,
                None | Some(Server::Builtin(BuiltinServer::Local))
            ),
            None => self.profile.name.is_builtin_local(),
        }
    }

    pub fn file_download_client(&self) -> &reqwest::Client {
        &self.file_download_client
    }

    pub fn worker_service_url(&self) -> &Url {
        &self.server_config.client_config.worker_url
    }

    /// The URL the built-in local server is reached at, after applying the manifest's
    /// `localServer` settings.
    pub fn builtin_local_url(&self) -> &Url {
        &self.server_config.builtin_local_url
    }

    pub fn selected_server_description(&self) -> String {
        let builtin_local_url = &self.server_config.builtin_local_url;
        match &self.manifest_environment {
            Some(env) => env
                .environment
                .to_formatted_server_context(builtin_local_url),
            None => self.profile.to_formatted_server_context(builtin_local_url),
        }
    }

    pub fn allow_insecure(&self) -> bool {
        self.server_config
            .client_config
            .service_http_client_config
            .allow_insecure
    }

    pub async fn account_id(&self) -> anyhow::Result<AccountId> {
        Ok(*self.golem_clients().await?.account_id())
    }

    pub async fn auth_token(&self) -> anyhow::Result<TokenSecret> {
        Ok(self.golem_clients().await?.auth_token().clone())
    }

    fn auth_config(&self) -> anyhow::Result<AuthenticationConfigWithSource> {
        match self.manifest_environment() {
            Some(env) => match &env.environment.server {
                Some(Server::Builtin(BuiltinServer::Local)) | None => {
                    Ok(AuthenticationConfigWithSource {
                        authentication: AuthenticationConfig::static_builtin_local(),
                        source: AuthenticationSource::ApplicationEnvironment(
                            ApplicationEnvironmentConfigId {
                                application_name: env.application_name.clone(),
                                environment_name: env.environment_name.clone(),
                                server_url: self.server_config.client_config.registry_url.clone(),
                            },
                        ),
                    })
                }
                Some(Server::Builtin(BuiltinServer::Cloud)) => {
                    if !self.profile.name.is_builtin_cloud() {
                        panic!(
                            "when using the builtin cloud environment, the selected profile must be the builtin cloud profile"
                        );
                    }
                    Ok(AuthenticationConfigWithSource {
                        authentication: self.profile.profile.auth.clone(),
                        source: AuthenticationSource::Profile(self.profile.name.clone()),
                    })
                }
                Some(Server::Custom(server)) => {
                    let app_env_cfg_id = ApplicationEnvironmentConfigId {
                        application_name: env.application_name.clone(),
                        environment_name: env.environment_name.clone(),
                        server_url: server.url.clone(),
                    };

                    let authentication = match &server.auth {
                        CustomServerAuth::OAuth2 { .. } => {
                            Config::get_application_environment(&self.config_dir, &app_env_cfg_id)?
                                .map(|cfg| AuthenticationConfig::OAuth2(cfg.auth))
                                .unwrap_or_default()
                        }
                        CustomServerAuth::Static { static_token } => {
                            let renderer = crate::command_handler::template::EnvVarRenderer::new();
                            let resolved_token =
                                renderer.render_str(static_token).map_err(|err| {
                                    let missing =
                                        renderer.missing_env_vars(static_token, &err);
                                    if missing.is_empty() {
                                        anyhow!(
                                            "Failed to substitute environment variable(s) in auth.staticToken: {err}"
                                        )
                                    } else {
                                        anyhow!(
                                            "Failed to substitute environment variable(s) ({}) in auth.staticToken: {err}",
                                            missing.join(", ")
                                        )
                                    }
                                })?;
                            AuthenticationConfig::static_token(resolved_token)
                        }
                    };

                    Ok(AuthenticationConfigWithSource {
                        authentication,
                        source: AuthenticationSource::ApplicationEnvironment(app_env_cfg_id),
                    })
                }
            },
            _ => Ok(AuthenticationConfigWithSource {
                authentication: self.profile.profile.auth.clone(),
                source: AuthenticationSource::Profile(self.profile.name.clone()),
            }),
        }
    }

    pub(crate) async fn initialize_for_clean(&self) {
        let mut state = self.app_context_state.write().await;
        state.app_context = None;
        state.omit_package_inspection = true;
    }

    pub(crate) async fn finish_clean(&self) {
        let mut state = self.app_context_state.write().await;
        state.app_context = None;
        state.omit_package_inspection = false;
    }

    pub async fn app_context_lock(
        &self,
    ) -> tokio::sync::RwLockReadGuard<'_, ApplicationContextState> {
        {
            let state = self.app_context_state.read().await;
            if state.app_context.is_some() {
                return state;
            }
        }

        {
            let _init = self.app_context_lock_mut().await;
        }

        self.app_context_state.read().await
    }

    pub async fn app_context_lock_mut(
        &self,
    ) -> anyhow::Result<tokio::sync::RwLockWriteGuard<'_, ApplicationContextState>> {
        let mut state = self.app_context_state.write().await;
        state
            .init(&self.app_context_config, &self.config_dir)
            .await?;
        Ok(state)
    }

    pub async fn task_result_marker_dir(&self) -> anyhow::Result<PathBuf> {
        let app_ctx = self.app_context_lock().await;
        let app_ctx = app_ctx.some_or_err()?;
        Ok(app_ctx.application().task_result_marker_dir())
    }

    pub fn app_template_repo(&self) -> anyhow::Result<&AppTemplateRepo> {
        AppTemplateRepo::get(self.dev_mode)
    }

    fn log_context_selection_once(&self) {
        self.selected_context_logging.get_or_init(|| {
            if self.help_mode {
                return;
            }

            let selected_server = self.selected_server_description();
            let (app, env, server, profile): (String, String, String, Option<String>) = {
                if let Some(env) = &self.manifest_environment {
                    (
                        env.application_name.0.clone(),
                        env.environment_name.0.clone(),
                        selected_server.clone(),
                        None,
                    )
                } else if let Some(environment_ref) = &self.environment_reference {
                    match environment_ref {
                        EnvironmentReference::Environment { environment_name } => (
                            "-".to_string(),
                            environment_name.0.clone(),
                            selected_server.clone(),
                            Some(self.profile.name.0.clone()),
                        ),
                        EnvironmentReference::ApplicationEnvironment {
                            application_name,
                            environment_name,
                        } => (
                            application_name.0.clone(),
                            environment_name.0.clone(),
                            selected_server.clone(),
                            Some(self.profile.name.0.clone()),
                        ),
                        EnvironmentReference::AccountApplicationEnvironment {
                            account_email,
                            application_name,
                            environment_name,
                            ..
                        } => (
                            format!("{}/{}", account_email, application_name.0),
                            environment_name.0.clone(),
                            selected_server.clone(),
                            Some(self.profile.name.0.clone()),
                        ),
                    }
                } else {
                    (
                        "-".to_string(),
                        "-".to_string(),
                        selected_server,
                        Some(self.profile.name.0.clone()),
                    )
                }
            };

            let opt_profile_formatted = profile
                .map(|profile| format!(", profile: {}", profile.log_color_highlight()))
                .unwrap_or_default();

            log_action(
                "Selected",
                format!(
                    "app: {app}, env: {env}, server: {server}{opt_profile_formatted}",
                    app = app.log_color_highlight(),
                    env = env.log_color_highlight(),
                    server = server.log_color_highlight(),
                ),
            );
        });
    }

    fn load_profile(
        global_flags: &GolemCliGlobalFlags,
        force_use_cloud_profile: bool,
    ) -> anyhow::Result<(NamedProfile, Option<ProfileName>)> {
        let config = Config::from_dir(&global_flags.config_dir())?;
        let explicit_profile_name = global_flags.profile.clone();

        let profile_name = force_use_cloud_profile
            .then(ProfileName::cloud)
            .or_else(|| explicit_profile_name.clone())
            .or_else(|| global_flags.local.then(ProfileName::local))
            .or_else(|| global_flags.cloud.then(ProfileName::cloud))
            .or(config.default_profile)
            .unwrap_or_else(ProfileName::local);

        let Some(profile) = config.profiles.get(&profile_name) else {
            bail!(ContextInitHintError::ProfileNotFound {
                profile_name,
                available_profile_names: config.profiles.keys().cloned().collect()
            });
        };

        Ok((
            NamedProfile {
                name: profile_name,
                profile: profile.clone(),
            },
            explicit_profile_name,
        ))
    }
}

#[derive(Clone)]
struct ResolvedServerConfig {
    builtin_local_url: Url,
    client_config: ClientConfig,
}

impl ResolvedServerConfig {
    fn new(
        manifest_environment: Option<&SelectedManifestEnvironment>,
        profile: &NamedProfile,
        manifest_local_server: Option<&ResolvedLocalServer>,
    ) -> anyhow::Result<Self> {
        // The manifest fields used here are validated while loading the manifest, so this only
        // fails for manifests that never passed validation.
        let builtin_local_url = resolved_builtin_local_url(
            manifest_local_server.and_then(|server| server.router_addr.as_deref()),
            manifest_local_server.and_then(|server| server.router_port),
        )?;

        Ok(Self::for_builtin_local_url(
            manifest_environment,
            profile,
            builtin_local_url,
        ))
    }

    /// Selects the client config for the resolved built-in local URL. A selected manifest
    /// environment always wins over the profile; without one, the built-in `local` and `cloud`
    /// profiles are bound to their built-in servers regardless of the connection fields stored
    /// in the config file, and only custom profiles use their stored URLs.
    fn for_builtin_local_url(
        manifest_environment: Option<&SelectedManifestEnvironment>,
        profile: &NamedProfile,
        builtin_local_url: Url,
    ) -> Self {
        let client_config = manifest_environment
            .map(|env| {
                ClientConfig::from_manifest_environment(&env.environment, &builtin_local_url)
            })
            .unwrap_or_else(|| match profile.name.builtin_server() {
                Some(server) => ClientConfig::from_server(&server, &builtin_local_url),
                None => ClientConfig::from(&profile.profile),
            });

        Self {
            builtin_local_url,
            client_config,
        }
    }
}

#[derive(Clone)]
struct ApplicationContextConfig {
    application_name: WithSource<ApplicationName>,
    environments: BTreeMap<EnvironmentName, Environment>,
    local_server: Option<WithSource<crate::model::app_raw::LocalServer>>,
    component_presets: ComponentPresetSelector,
    builtin_local_url: Url,
    wasm_rpc_client_build_offline: bool,
    dev_mode: bool,
    enable_wasmtime_fs_cache: bool,
}

impl ApplicationContextConfig {
    pub fn new(
        global_flags: &GolemCliGlobalFlags,
        application_preload: ApplicationPreload,
        component_presets: ComponentPresetSelector,
        builtin_local_url: Url,
    ) -> Self {
        Self {
            application_name: application_preload.application_name,
            environments: application_preload.environments,
            local_server: application_preload.local_server,
            component_presets,
            builtin_local_url,
            wasm_rpc_client_build_offline: global_flags.wasm_rpc_offline,
            dev_mode: global_flags.dev_mode,
            enable_wasmtime_fs_cache: global_flags.enable_wasmtime_fs_cache,
        }
    }
}

pub(crate) fn application_source_from_global_flags(
    global_flags: &GolemCliGlobalFlags,
) -> ApplicationSourceMode {
    if global_flags.disable_app_manifest_discovery {
        ApplicationSourceMode::None
    } else {
        match &global_flags.app_manifest_path {
            Some(root_manifest) => ApplicationSourceMode::ByRootManifest(root_manifest.clone()),
            None => ApplicationSourceMode::Automatic,
        }
    }
}

fn application_root_manifest(source: &ApplicationSourceMode, cwd: &Path) -> Option<PathBuf> {
    match source {
        ApplicationSourceMode::Automatic => crate::app::context::find_main_source_from(cwd),
        ApplicationSourceMode::ByRootManifest(path) => {
            Some(crate::fs::absolute_lexical_path_from_base_dir(path, cwd))
        }
        ApplicationSourceMode::Preloaded(loaded) => Some(loaded.root_manifest.clone()),
        ApplicationSourceMode::None => None,
    }
}

#[derive()]
pub struct ApplicationContextState {
    yes: bool,
    should_colorize: bool,
    app_source_mode: Option<ApplicationSourceMode>,
    pub silent_init: bool,
    omit_package_inspection: bool,

    app_context: Option<Result<Option<ApplicationContext>, Arc<anyhow::Error>>>,
}

impl ApplicationContextState {
    pub fn new(yes: bool, should_colorize: bool, source_mode: ApplicationSourceMode) -> Self {
        Self {
            yes,
            should_colorize,
            app_source_mode: Some(source_mode),
            silent_init: false,
            omit_package_inspection: false,
            app_context: None,
        }
    }

    async fn init(
        &mut self,
        config: &Option<ApplicationContextConfig>,
        config_dir: &Path,
    ) -> anyhow::Result<()> {
        if self.app_context.is_some() {
            return Ok(());
        }

        let Some(config) = config else {
            self.app_context = Some(Ok(None));
            return Ok(());
        };

        let _log_output = self
            .silent_init
            .then(|| LogOutput::new(Output::TracingDebug));

        let app_config = ApplicationConfig {
            offline: config.wasm_rpc_client_build_offline,
            dev_mode: config.dev_mode,
            should_colorize: self.should_colorize,
            enable_wasmtime_fs_cache: config.enable_wasmtime_fs_cache,
        };

        debug!(app_config = ?app_config, "Initializing application context");

        self.app_context = Some(
            ApplicationContext::new(
                self.app_source_mode
                    .as_ref()
                    .expect("ApplicationContextState.app_source_mode is not set")
                    .clone(),
                app_config,
                config.application_name.clone(),
                config.environments.clone(),
                config.local_server.clone(),
                config.component_presets.clone(),
                config.builtin_local_url.clone(),
                config_dir,
                !self.omit_package_inspection,
            )
            .await
            .map_err(Arc::new),
        );

        if !self.silent_init
            && let Some(Ok(Some(app_ctx))) = &self.app_context
            && app_ctx.loaded_with_warnings()
            && !InteractiveHandler::confirm_manifest_app_warning(self.yes)?
        {
            bail!(NonSuccessfulExit)
        }

        Ok(())
    }

    pub fn opt(&self) -> anyhow::Result<Option<&ApplicationContext>> {
        match &self.app_context {
            Some(Ok(None)) => Ok(None),
            Some(Ok(Some(app_ctx))) => Ok(Some(app_ctx)),
            Some(Err(err)) => Err(anyhow!(err.clone())),
            None => unreachable!("Uninitialized application context"),
        }
    }

    pub fn opt_mut(&mut self) -> anyhow::Result<Option<&mut ApplicationContext>> {
        match &mut self.app_context {
            Some(Ok(None)) => Ok(None),
            Some(Ok(Some(app_ctx))) => Ok(Some(app_ctx)),
            Some(Err(err)) => Err(anyhow!(err.clone())),
            None => unreachable!("Uninitialized application context"),
        }
    }

    pub fn some_or_err(&self) -> anyhow::Result<&ApplicationContext> {
        match &self.app_context {
            Some(Ok(None)) => Err(anyhow!(HintError::NoApplicationManifestFound)),
            Some(Ok(Some(app_ctx))) => Ok(app_ctx),
            Some(Err(err)) => Err(anyhow!(err.clone())),
            None => unreachable!("Uninitialized application context"),
        }
    }

    pub fn some_or_err_mut(&mut self) -> anyhow::Result<&mut ApplicationContext> {
        match &mut self.app_context {
            Some(Ok(None)) => Err(anyhow!(HintError::NoApplicationManifestFound)),
            Some(Ok(Some(app_ctx))) => Ok(app_ctx),
            Some(Err(err)) => Err(anyhow!(err.clone())),
            None => unreachable!("Uninitialized application context"),
        }
    }
}

pub struct Caches {
    pub component_revision:
        Cache<(ComponentId, ComponentRevision), (), ComponentDto, Arc<anyhow::Error>>,
    pub http_api_deployment_revision: Cache<
        (HttpApiDeploymentId, HttpApiDeploymentRevision),
        (),
        HttpApiDeployment,
        Arc<anyhow::Error>,
    >,
    pub plugin_grants: Cache<
        EnvironmentId,
        (),
        HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>,
        Arc<anyhow::Error>,
    >,
}

impl Default for Caches {
    fn default() -> Self {
        Self::new()
    }
}

impl Caches {
    pub fn new() -> Self {
        Self {
            component_revision: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "component_revision",
            ),
            http_api_deployment_revision: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "http_api_deployment_revision",
            ),
            plugin_grants: Cache::new(
                None,
                FullCacheEvictionMode::None,
                BackgroundEvictionMode::None,
                "plugin_grants",
            ),
        }
    }
}

#[cfg(test)]
mod test {
    use super::{ResolvedServerConfig, application_source_from_global_flags};
    use crate::command::GolemCliCommand;
    use crate::config::{
        AuthenticationConfig, DEFAULT_CLOUD_URL, NamedProfile, Profile, ProfileName,
    };
    use crate::context::Context;
    use crate::log::Output;
    use crate::model::app_raw::{
        BuiltinServer, CustomServer, CustomServerAuth, Environment, Server,
    };
    use crate::model::environment::SelectedManifestEnvironment;
    use clap::Parser;
    use golem_common::model::application::ApplicationName;
    use golem_common::model::environment::EnvironmentName;
    use poem::listener::{Acceptor, Listener};
    use std::marker::PhantomData;
    use std::sync::{Arc, Mutex};
    use test_r::test;
    use url::Url;

    struct CheckSend<T: Send>(PhantomData<T>);
    struct CheckSync<T: Sync>(PhantomData<T>);

    #[test]
    fn test_context_is_send_sync() {
        let _ = CheckSend::<Context>(PhantomData);
        let _ = CheckSync::<Context>(PhantomData);
    }

    #[test]
    #[test_r::always_capture]
    #[test_r::timeout("15s")]
    async fn reload_keeps_manifest_confirmation_separate_from_tool_confirmation() {
        use crate::command::GolemCliCommand;
        use crate::command_handler::interactive::refuse_prompts;
        use crate::context::Cancellation;
        use crate::error::InputRequired;
        use crate::model::environment::{
            ResolvedEnvironmentIdentity, ResolvedEnvironmentIdentitySource,
        };
        use clap::Parser;
        use golem_common::model::account::{AccountEmail, AccountId};
        use golem_common::model::application::ApplicationId;
        use golem_common::model::environment::{Environment, EnvironmentId, EnvironmentRevision};
        use std::path::PathBuf;

        struct RestoreDirectory(PathBuf);

        impl Drop for RestoreDirectory {
            fn drop(&mut self) {
                std::env::set_current_dir(&self.0).unwrap();
            }
        }

        refuse_prompts();
        for manifest_confirmed in [true, false] {
            let project = tempfile::tempdir().unwrap();
            let config = tempfile::tempdir().unwrap();
            let _working_directory = RestoreDirectory(std::env::current_dir().unwrap());
            let manifest = project.path().join("golem.yaml");
            let source = "manifestVersion: 2.0.0\napp: reload-confirmation\nenvironments:\n  local: {server: local}\n";
            std::fs::write(&manifest, source).unwrap();
            let mut flags = GolemCliCommand::try_parse_from([
                "golem-cli",
                "--config-dir",
                config.path().to_str().unwrap(),
                "--app-manifest-path",
                manifest.to_str().unwrap(),
                "build",
            ])
            .unwrap()
            .global_flags;
            flags.yes = manifest_confirmed;
            let app_source = application_source_from_global_flags(&flags);
            let ctx = Context::new(flags, None, app_source).await.unwrap();
            let server_environment = Environment {
                id: EnvironmentId::new(),
                revision: EnvironmentRevision::INITIAL,
                application_id: ApplicationId::new(),
                application_name: ApplicationName("reload-confirmation".to_string()),
                name: EnvironmentName("local".to_string()),
                diff_model_version: golem_common::base_model::diff::DIFF_MODEL_VERSION,
                compatibility_check: true,
                tool_compatibility_mode: Default::default(),
                version_check: true,
                security_overrides: false,
                owner_account_id: AccountId::new(),
                owner_account_email: AccountEmail::new("test@example.com"),
                current_deployment: None,
            };
            let environment = ResolvedEnvironmentIdentity {
                source: ResolvedEnvironmentIdentitySource::DefaultFromManifest,
                account_id: server_environment.owner_account_id,
                application_id: server_environment.application_id,
                application_name: server_environment.application_name.clone(),
                environment_id: server_environment.id,
                environment_name: server_environment.name.clone(),
                server_environment,
            };
            let call = ctx
                .for_tool_call(!manifest_confirmed, environment, Cancellation::default())
                .await
                .unwrap();
            let outdated = source.replace("2.0.0", "1.5.0");
            std::fs::write(&manifest, &outdated).unwrap();
            let result = call.reload_application().await;
            assert_eq!(result.is_ok(), manifest_confirmed, "{result:?}");
            let current = std::fs::read_to_string(&manifest).unwrap();
            if manifest_confirmed {
                assert!(current.contains("manifestVersion: 2.0.0"));
            } else {
                assert!(result.unwrap_err().is::<InputRequired>());
                assert_eq!(current, outdated);
            }
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn local_startup_and_server_id_discovery_send_no_credentials() {
        let acceptor = poem::listener::TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();
        let port = acceptor.local_addr()[0].as_socket_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let endpoint = poem::endpoint::make({
            let requests = requests.clone();
            move |request| {
                requests.lock().unwrap().push((
                    request.uri().path().to_string(),
                    request.headers().contains_key("authorization"),
                ));
                async {
                    poem::web::Json(
                        serde_json::json!({"version": "1.2.3", "serverId": "not-an-issuer"}),
                    )
                }
            }
        });
        let server = tokio::spawn(poem::Server::new_with_acceptor(acceptor).run(endpoint));
        let config_dir = tempfile::tempdir().unwrap();
        let command = GolemCliCommand::try_parse_from([
            "golem",
            "-X",
            "--profile",
            "local",
            "--config-dir",
            config_dir.path().to_str().unwrap(),
            "account",
            "get",
        ])
        .unwrap();
        let app_source = application_source_from_global_flags(&command.global_flags);
        let mut context = Context::new(command.global_flags, Some(Output::None), app_source)
            .await
            .unwrap();
        let url = Url::parse(&format!("http://fixture:password@127.0.0.1:{port}")).unwrap();
        context.server_config =
            ResolvedServerConfig::for_builtin_local_url(None, &local_profile(), url);

        let error = context.golem_clients().await.err().unwrap();
        server.abort();
        assert_eq!(
            *requests.lock().unwrap(),
            [
                ("/healthcheck".to_string(), false),
                ("/version".to_string(), false)
            ]
        );
        assert_eq!(
            error.to_string(),
            "The server returned an invalid server ID"
        );
    }

    fn local_url() -> Url {
        Url::parse("http://192.0.2.10:9891").unwrap()
    }

    fn manifest_environment(server: Option<Server>) -> SelectedManifestEnvironment {
        SelectedManifestEnvironment {
            application_name: ApplicationName("test-app".to_string()),
            environment_name: EnvironmentName("test-env".to_string()),
            environment: Environment {
                default: None,
                account: None,
                server,
                component_presets: Default::default(),
                cli: None,
                deployment: None,
                version: None,
                tools: None,
            },
        }
    }

    fn custom_profile(url: &Url) -> NamedProfile {
        NamedProfile {
            name: ProfileName("my-profile".to_string()),
            profile: Profile {
                custom_url: Some(url.clone()),
                custom_worker_url: None,
                allow_insecure: false,
                config: Default::default(),
                auth: AuthenticationConfig::static_builtin_local(),
            },
        }
    }

    fn local_profile() -> NamedProfile {
        NamedProfile {
            name: ProfileName::local(),
            profile: Profile::default_local_profile(),
        }
    }

    /// A built-in profile as it may look in an older or hand-edited config file: connection
    /// fields are stored, but must not be used.
    fn builtin_profile_with_stored_connection(name: ProfileName) -> NamedProfile {
        NamedProfile {
            name,
            profile: Profile {
                custom_url: Some(Url::parse("http://stale-stored-url:1111").unwrap()),
                custom_worker_url: Some(Url::parse("http://stale-stored-worker-url:2222").unwrap()),
                allow_insecure: true,
                config: Default::default(),
                auth: AuthenticationConfig::static_builtin_local(),
            },
        }
    }

    #[test]
    fn manifest_local_environment_uses_resolved_local_url() {
        for server in [Some(Server::Builtin(BuiltinServer::Local)), None] {
            let config = ResolvedServerConfig::for_builtin_local_url(
                Some(&manifest_environment(server.clone())),
                &custom_profile(&Url::parse("http://unused-profile-url:1234").unwrap()),
                local_url(),
            );

            assert_eq!(config.builtin_local_url, local_url());
            assert_eq!(config.client_config.registry_url, local_url());
            assert_eq!(config.client_config.worker_url, local_url());
        }
    }

    #[test]
    fn manifest_cloud_environment_ignores_resolved_local_url() {
        let config = ResolvedServerConfig::for_builtin_local_url(
            Some(&manifest_environment(Some(Server::Builtin(
                BuiltinServer::Cloud,
            )))),
            &local_profile(),
            local_url(),
        );

        let cloud_url = Url::parse(DEFAULT_CLOUD_URL).unwrap();
        assert_eq!(config.client_config.registry_url, cloud_url);
        assert_eq!(config.client_config.worker_url, cloud_url);
    }

    #[test]
    fn manifest_custom_environment_ignores_resolved_local_url() {
        let custom_url = Url::parse("http://custom-server:1234").unwrap();
        let config = ResolvedServerConfig::for_builtin_local_url(
            Some(&manifest_environment(Some(Server::Custom(Box::new(
                CustomServer {
                    url: custom_url.clone(),
                    worker_url: None,
                    allow_insecure: None,
                    auth: CustomServerAuth::Static {
                        static_token: "token".to_string(),
                    },
                },
            ))))),
            &local_profile(),
            local_url(),
        );

        assert_eq!(config.client_config.registry_url, custom_url);
        assert_eq!(config.client_config.worker_url, custom_url);
    }

    #[test]
    fn builtin_local_profile_without_manifest_environment_uses_resolved_local_url() {
        let config =
            ResolvedServerConfig::for_builtin_local_url(None, &local_profile(), local_url());

        assert_eq!(config.client_config.registry_url, local_url());
        assert_eq!(config.client_config.worker_url, local_url());
    }

    #[test]
    fn builtin_profiles_ignore_stored_connection_fields() {
        let config = ResolvedServerConfig::for_builtin_local_url(
            None,
            &builtin_profile_with_stored_connection(ProfileName::local()),
            local_url(),
        );
        assert_eq!(config.client_config.registry_url, local_url());
        assert_eq!(config.client_config.worker_url, local_url());
        assert!(
            !config
                .client_config
                .service_http_client_config
                .allow_insecure
        );

        let config = ResolvedServerConfig::for_builtin_local_url(
            None,
            &builtin_profile_with_stored_connection(ProfileName::cloud()),
            local_url(),
        );
        let cloud_url = Url::parse(DEFAULT_CLOUD_URL).unwrap();
        assert_eq!(config.client_config.registry_url, cloud_url);
        assert_eq!(config.client_config.worker_url, cloud_url);
        assert!(
            !config
                .client_config
                .service_http_client_config
                .allow_insecure
        );
    }

    #[test]
    fn custom_profile_without_manifest_environment_ignores_resolved_local_url() {
        let profile_url = Url::parse("http://profile-server:4321").unwrap();
        let config = ResolvedServerConfig::for_builtin_local_url(
            None,
            &custom_profile(&profile_url),
            local_url(),
        );

        assert_eq!(config.client_config.registry_url, profile_url);
        assert_eq!(config.client_config.worker_url, profile_url);
        // The built-in local URL stays resolved even when the client does not target it.
        assert_eq!(config.builtin_local_url, local_url());
    }
}

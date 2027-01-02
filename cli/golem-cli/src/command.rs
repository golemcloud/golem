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

use crate::app::template::AppTemplateName;
use crate::command::account::AccountSubcommand;
use crate::command::agent_type::AgentTypeSubcommand;
use crate::command::api::ApiSubcommand;
use crate::command::api::secret::SecretSubcommand;
use crate::command::api_token::ApiTokenSubcommand;
use crate::command::card::CardSubcommand;
use crate::command::component::ComponentSubcommand;
use crate::command::config::ConfigSubcommand;
use crate::command::environment::EnvironmentSubcommand;
use crate::command::exec::ExecSubcommand;
use crate::command::invocation::InvocationSubcommand;
use crate::command::mcp::McpSubcommand;
use crate::command::plugin::PluginSubcommand;
use crate::command::profile::ProfileSubcommand;
use crate::command::resource_definition::ResourceDefinitionSubcommand;
use crate::command::retry_policy::RetryPolicySubcommand;
#[cfg(feature = "server-commands")]
use crate::command::server::ServerSubcommand;
use crate::command::shared_args::{
    BuildArgs, ForceBuildArg, OptionalComponentName, OptionalComponentNames, PostDeployArgs,
};
use crate::command::tool::ToolSubcommand;
use crate::command::volume::VolumeSubcommand;
use crate::command::worker::AgentSubcommand;
use crate::config::ProfileName;
use crate::error::ShowClapHelpTarget;
use crate::model::agent::{AgentUpdateMode, RawAgentId};
use crate::model::app::ComponentPresetName;
use crate::model::cli_command_metadata::{CliCommandMetadata, CliMetadataFilter};
use crate::model::environment::EnvironmentReference;
use crate::model::format::Format;
use crate::model::language::GuestLanguage;
use crate::model::repl::ReplLanguage;
use crate::{command_name, version};
use anyhow::{Context as AnyhowContext, anyhow};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, Parser};
use clap::{Command, CommandFactory, Subcommand};
use clap_verbosity_flag::{ErrorLevel, LogLevel};
use golem_common::base_model::tool::ToolName;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::application::ApplicationName;
use golem_common::model::component::{ComponentName, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use lenient_bool::LenientBool;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

/// Golem Command Line Interface
#[derive(Debug, Parser)]
#[command(
    bin_name = command_name(),
    display_name = command_name(),
    long_version = version(),
    after_long_help = crate::command_glossary::CONCEPTS,
)]
pub struct GolemCliCommand {
    #[command(flatten)]
    pub global_flags: GolemCliGlobalFlags,

    #[clap(subcommand)]
    pub subcommand: GolemCliSubcommand,
}

impl GolemCliCommand {
    pub fn collect_metadata() -> CliCommandMetadata {
        CliCommandMetadata::new(&Self::command())
    }

    pub fn collect_metadata_for_repl() -> CliCommandMetadata {
        CliCommandMetadata::new_filtered(
            &GolemCliCommand::command(),
            &CliMetadataFilter {
                command_path_prefix_exclude: vec![
                    vec!["account"],
                    vec!["api-token"],
                    vec!["clean"],
                    vec!["completion"],
                    vec!["generate-bridge"],
                    vec!["mcp"],
                    vec!["new"],
                    vec!["output-schema"],
                    vec!["plugin"],
                    vec!["profile"],
                    vec!["repl"],
                    vec!["server"],
                    vec!["ssh"],
                ],
                arg_id_exclude: vec![
                    "app_manifest_path",
                    "cloud",
                    "config_dir",
                    "dev_mode",
                    "disable_app_manifest_discovery",
                    "environment",
                    "local",
                    "preset",
                    "profile",
                    "show_secrets",
                ],
                exclude_hidden: true,
            },
        )
    }
}

// NOTE: inlined from clap-verbosity-flag, so we can override display order,
//       check for possible changes when upgrading clap-verbosity-flag
#[derive(clap::Args, Debug, Clone, Copy, Default)]
#[command(about = None, long_about = None, next_help_heading = "Global options")]
pub struct Verbosity<L: LogLevel = ErrorLevel> {
    #[arg(
        long,
        short = 'v',
        action = clap::ArgAction::Count,
        global = true,
        help = L::verbose_help(),
        long_help = L::verbose_long_help(),
        display_order = 201
    )]
    verbose: u8,

    #[arg(
        long,
        short = 'q',
        action = clap::ArgAction::Count,
        global = true,
        help = L::quiet_help(),
        long_help = L::quiet_long_help(),
        conflicts_with = "verbose",
        display_order = 202
    )]
    quiet: u8,

    #[arg(skip)]
    phantom: std::marker::PhantomData<L>,
}

impl Verbosity {
    pub fn as_clap_verbosity_flag(self) -> clap_verbosity_flag::Verbosity {
        clap_verbosity_flag::Verbosity::new(self.verbose, self.quiet)
    }
}

#[derive(Debug, Clone, Default, Args)]
#[command(next_help_heading = "Global options")]
pub struct GolemCliGlobalFlags {
    /// Output format, defaults to text, unless specified by the selected profile
    #[arg(long, short = 'F', global = true, display_order = 101)]
    pub format: Option<Format>,

    /// Select Golem environment by name
    #[arg(long, short = 'E', global = true, display_order = 102)]
    pub environment: Option<EnvironmentReference>,

    /// Select "local" environment from the manifest, or "local" profile
    #[arg(long, short = 'L', global = true, conflicts_with_all = ["cloud"], display_order = 103)]
    pub local: bool,

    /// Select "cloud" environment from the manifest, or "cloud" profile
    #[arg(long, short = 'C', global = true, conflicts_with_all = ["local"], display_order = 104)]
    pub cloud: bool,

    /// Custom path to the root application manifest (golem.yaml)
    #[arg(long, short = 'A', global = true, display_order = 105)]
    pub app_manifest_path: Option<PathBuf>,

    /// Disable automatic searching for application manifests
    #[arg(long, short = 'X', global = true, display_order = 106)]
    pub disable_app_manifest_discovery: bool,

    /// Select custom component presets
    #[arg(
        long,
        short = 'P',
        global = true,
        value_delimiter = ',',
        display_order = 107
    )]
    pub preset: Vec<ComponentPresetName>,

    /// Select Golem profile by name
    #[arg(long, global = true, display_order = 108)]
    pub profile: Option<ProfileName>,

    /// Custom path to the config directory (defaults to $HOME/.golem)
    #[arg(long, global = true, display_order = 109)]
    config_dir: Option<PathBuf>,

    /// Automatically answer "yes" to any interactive confirm questions
    #[arg(long, short = 'Y', global = true, display_order = 110)]
    pub yes: bool,

    /// Show secret and sensitive values that are masked by default
    #[arg(long, global = true, display_order = 111)]
    pub show_secrets: bool,

    /// Enable experimental, development-only features
    #[arg(long, global = true, display_order = 112)]
    pub dev_mode: bool,

    #[command(flatten)]
    verbosity: Verbosity,

    #[arg(skip)]
    pub wasm_rpc_offline: bool,

    #[arg(skip)]
    http_batch_size: Option<u64>,

    #[arg(skip)]
    http_parallelism: Option<usize>,

    #[arg(skip)]
    agent_stream_ping_interval: Option<Duration>,

    #[arg(skip)]
    pub auth_token: Option<String>,

    #[arg(skip)]
    pub server_no_limit_change: bool,

    #[arg(skip)]
    pub enable_wasmtime_fs_cache: bool,
}

impl GolemCliGlobalFlags {
    pub fn with_env_overrides(mut self) -> anyhow::Result<GolemCliGlobalFlags> {
        if self.profile.is_none()
            && let Ok(profile) = std::env::var("GOLEM_PROFILE")
        {
            self.profile = Some(profile.into());
        }

        if self.environment.is_none()
            && let Ok(environment) = std::env::var("GOLEM_ENVIRONMENT")
        {
            self.environment = Some(
                EnvironmentReference::try_from(environment)
                    .map_err(|err| anyhow!(err))
                    .context("Failed to parse GOLEM_ENVIRONMENT environment variable")?,
            );
        }

        if self.app_manifest_path.is_none()
            && let Ok(app_manifest_path) = std::env::var("GOLEM_APP_MANIFEST_PATH")
        {
            self.app_manifest_path = Some(PathBuf::from(app_manifest_path));
        }

        if !self.disable_app_manifest_discovery
            && let Ok(disable) = std::env::var("GOLEM_DISABLE_APP_MANIFEST_DISCOVERY")
        {
            self.disable_app_manifest_discovery = disable
                .parse::<LenientBool>()
                .map(|b| b.into())
                .unwrap_or_default()
        }

        if self.preset.is_empty()
            && let Ok(preset) = std::env::var("GOLEM_PRESET")
        {
            self.preset = preset
                .split(',')
                .map(|preset| preset.parse())
                .collect::<Result<Vec<_>, String>>()
                .map_err(|err| anyhow!(err))?;
        }

        if let Ok(offline) = std::env::var("GOLEM_WASM_RPC_OFFLINE") {
            self.wasm_rpc_offline = offline
                .parse::<LenientBool>()
                .map(|b| b.into())
                .unwrap_or_default()
        }

        if let Ok(batch_size) = std::env::var("GOLEM_HTTP_BATCH_SIZE") {
            self.http_batch_size =
                Some(batch_size.parse().with_context(|| {
                    format!("Failed to parse GOLEM_HTTP_BATCH_SIZE: {batch_size}")
                })?)
        }

        if let Ok(parallelism) = std::env::var("GOLEM_HTTP_PARALLELISM") {
            self.http_parallelism = Some(parallelism.parse().with_context(|| {
                format!("Failed to parse GOLEM_HTTP_PARALLELISM: {parallelism}")
            })?)
        }

        if let Ok(interval) = std::env::var("GOLEM_AGENT_STREAM_PING_INTERVAL") {
            self.agent_stream_ping_interval = Some(parse_agent_stream_ping_interval(&interval)?);
        }

        if let Ok(auth_token) = std::env::var("GOLEM_AUTH_TOKEN") {
            self.auth_token = Some(
                auth_token
                    .parse()
                    .context("Failed to parse GOLEM_AUTH_TOKEN, expected uuid")?,
            );
        }

        if let Ok(server_no_limit_change) = std::env::var("GOLEM_SERVER_NO_LIMIT_CHANGE") {
            self.server_no_limit_change = server_no_limit_change
                .parse::<LenientBool>()
                .map(|b| b.into())
                .unwrap_or_default()
        }

        if let Ok(enable_wasmtime_fs_cache) = std::env::var("GOLEM_ENABLE_WASMTIME_FS_CACHE") {
            self.enable_wasmtime_fs_cache = enable_wasmtime_fs_cache
                .parse::<LenientBool>()
                .map(|b| b.into())
                .unwrap_or_default()
        }

        Ok(self)
    }

    pub fn config_dir(&self) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(|| dirs::home_dir().unwrap().join(".golem"))
    }

    pub fn http_batch_size(&self) -> u64 {
        self.http_batch_size.unwrap_or(50)
    }

    pub fn http_parallelism(&self) -> usize {
        self.http_parallelism.unwrap_or(4)
    }

    pub fn agent_stream_ping_interval(&self) -> Duration {
        self.agent_stream_ping_interval
            .unwrap_or_else(|| Duration::from_secs(1))
    }

    pub fn verbosity(&self) -> clap_verbosity_flag::Verbosity {
        self.verbosity.as_clap_verbosity_flag()
    }
}

/// Parses `GOLEM_AGENT_STREAM_PING_INTERVAL` (an ISO-8601 duration) and rejects a
/// non-positive value: streaming feeds this into `tokio::time::interval`, which panics
/// on a zero duration, so a zero here must surface as a clean CLI configuration error.
fn parse_agent_stream_ping_interval(value: &str) -> anyhow::Result<Duration> {
    let duration: Duration = iso8601::duration(value)
        .map_err(|err| {
            anyhow!("Failed to parse GOLEM_AGENT_STREAM_PING_INTERVAL ({value}): {err}")
        })?
        .into();
    if duration.is_zero() {
        return Err(anyhow!(
            "GOLEM_AGENT_STREAM_PING_INTERVAL must be a positive duration, got {value}"
        ));
    }
    Ok(duration)
}

#[derive(Debug, Default, Parser)]
#[command(ignore_errors = true)]
pub struct GolemCliFallbackCommand {
    #[command(flatten)]
    pub global_flags: GolemCliGlobalFlags,

    pub positional_args: Vec<String>,

    #[arg(skip)]
    pub parse_error: Option<clap::Error>,
}

impl GolemCliFallbackCommand {
    fn try_parse_from<I, T>(args: I, with_env_overrides: bool) -> anyhow::Result<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let args = args
            .into_iter()
            .map(|arg| arg.into())
            .filter(|arg| arg != "-h" && arg != "--help")
            .collect::<Vec<OsString>>();

        let mut cmd = <Self as Parser>::try_parse_from(args).unwrap_or_else(|error| {
            GolemCliFallbackCommand {
                parse_error: Some(error),
                ..Self::default()
            }
        });

        if with_env_overrides {
            cmd.global_flags = cmd.global_flags.with_env_overrides()?;
        }

        Ok(cmd)
    }
}

impl GolemCliCommand {
    pub fn try_parse_from_lenient<I, T>(
        iterator: I,
        with_env_overrides: bool,
    ) -> GolemCliCommandParseResult
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let args = iterator
            .into_iter()
            .map(|arg| arg.into())
            .collect::<Vec<OsString>>();

        match Self::try_parse_from_with_agent_hints(&args) {
            Ok(mut command) => {
                if with_env_overrides {
                    match command.global_flags.with_env_overrides() {
                        Ok(global_flags) => {
                            command.global_flags = global_flags;
                        }
                        Err(err) => {
                            return GolemCliCommandParseResult::Error {
                                error: clap::Error::raw(ErrorKind::InvalidValue, err),
                                fallback_command: Default::default(),
                            };
                        }
                    }
                }
                GolemCliCommandParseResult::FullMatch(command)
            }
            Err(error) => {
                let fallback_command =
                    match GolemCliFallbackCommand::try_parse_from(&args, with_env_overrides) {
                        Ok(fallback_command) => fallback_command,
                        Err(err) => {
                            return GolemCliCommandParseResult::Error {
                                error: clap::Error::raw(ErrorKind::InvalidValue, err),
                                fallback_command: Default::default(),
                            };
                        }
                    };

                let partial_match = match error.kind() {
                    ErrorKind::DisplayHelp => {
                        let positional_args = fallback_command
                            .positional_args
                            .iter()
                            .map(|arg| arg.as_ref())
                            .collect::<Vec<_>>();
                        match positional_args.as_slice() {
                            [] => Some(GolemCliCommandPartialMatch::AppHelp),
                            ["exec"] => Some(GolemCliCommandPartialMatch::AppMissingSubcommandHelp),
                            ["component"] => Some(GolemCliCommandPartialMatch::ComponentHelp),
                            ["agent" | "actor"] => Some(GolemCliCommandPartialMatch::AgentHelp),
                            _ => None,
                        }
                    }
                    ErrorKind::MissingRequiredArgument => {
                        error.context().find_map(|context| match context {
                            (ContextKind::InvalidArg, ContextValue::Strings(args)) => {
                                Self::match_invalid_arg(
                                    &fallback_command.positional_args,
                                    args,
                                    &Self::invalid_arg_matchers(),
                                )
                            }
                            _ => None,
                        })
                    }
                    ErrorKind::MissingSubcommand
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                        let positional_args = fallback_command
                            .positional_args
                            .iter()
                            .map(|arg| arg.as_ref())
                            .collect::<Vec<_>>();
                        match positional_args.as_slice() {
                            [] => Some(GolemCliCommandPartialMatch::AppMissingSubcommandHelp),
                            ["exec"] => Some(GolemCliCommandPartialMatch::AppMissingSubcommandHelp),
                            ["component"] => {
                                Some(GolemCliCommandPartialMatch::ComponentMissingSubcommandHelp)
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };

                match partial_match {
                    Some(partial_match) => GolemCliCommandParseResult::ErrorWithPartialMatch {
                        error,
                        fallback_command,
                        partial_match,
                    },
                    None => GolemCliCommandParseResult::Error {
                        error,
                        fallback_command,
                    },
                }
            }
        }
    }

    /// Same as the auto-generated `GolemCliCommand::try_parse_from`, except
    /// the underlying `clap::Command` may be augmented with agent-only help
    /// hints before parsing. This is the only way to influence what clap
    /// renders for `--help` (clap renders help from the `Command` itself,
    /// not from the parsed struct).
    fn try_parse_from_with_agent_hints(args: &[OsString]) -> Result<GolemCliCommand, clap::Error> {
        use clap::FromArgMatches;

        let mut cmd = <GolemCliCommand as CommandFactory>::command();
        if crate::agent_help_hints::is_agent_help_enabled() {
            crate::agent_help_hints::augment_command_with_skill_links(&mut cmd);
        }
        let matches = cmd.try_get_matches_from_mut(args)?;
        GolemCliCommand::from_arg_matches(&matches)
    }

    fn invalid_arg_matchers() -> Vec<InvalidArgMatcher> {
        vec![
            InvalidArgMatcher {
                subcommands: vec!["actor", "invoke"],
                found_positional_args: vec![],
                missing_positional_arg: "agent_id",
                to_partial_match: |_| GolemCliCommandPartialMatch::AgentInvokeMissingAgentName,
            },
            InvalidArgMatcher {
                subcommands: vec!["actor", "invoke"],
                found_positional_args: vec!["agent_id"],
                missing_positional_arg: "function_name",
                to_partial_match: |args| {
                    GolemCliCommandPartialMatch::AgentInvokeMissingFunctionName {
                        agent_id: args[0].clone().into(),
                    }
                },
            },
            InvalidArgMatcher {
                subcommands: vec!["profile", "switch"],
                missing_positional_arg: "profile_name",
                found_positional_args: vec![],
                to_partial_match: |_| GolemCliCommandPartialMatch::ProfileSwitchMissingProfileName,
            },
        ]
    }

    fn match_invalid_arg(
        positional_args: &[String],
        error_context_args: &[String],
        matchers: &[InvalidArgMatcher],
    ) -> Option<GolemCliCommandPartialMatch> {
        let command = Self::command();

        let positional_args = positional_args
            .iter()
            .map(|str| str.as_str())
            .collect::<Vec<_>>();

        for matcher in matchers {
            if positional_args.len() < matcher.subcommands.len() {
                continue;
            }

            let missing_arg_error_name =
                format!("<{}>", matcher.missing_positional_arg.to_uppercase());
            let missing_args_error_name = format!("{missing_arg_error_name}...");
            if !error_context_args.contains(&missing_arg_error_name)
                && !error_context_args.contains(&missing_args_error_name)
            {
                continue;
            }

            let mut command = &command;
            let matches_subcommands =
                positional_args
                    .iter()
                    .zip(&matcher.subcommands)
                    .all(|(actual, expected)| {
                        let subcommand = command.find_subcommand(expected).unwrap();
                        let matches = *actual == subcommand.get_name()
                            || subcommand.get_all_aliases().any(|alias| alias == *actual);
                        command = subcommand;
                        matches
                    });
            if !matches_subcommands {
                continue;
            }

            let positional_arg_ids_to_idx = command
                .get_arguments()
                .filter(|arg| arg.is_positional())
                .enumerate()
                .map(|(idx, arg)| (arg.get_id().to_string(), idx))
                .collect::<HashMap<_, _>>();

            let mut found_args = Vec::<String>::with_capacity(matcher.found_positional_args.len());
            for expected_arg_name in &matcher.found_positional_args {
                let Some(idx) = positional_arg_ids_to_idx.get(*expected_arg_name) else {
                    break;
                };
                let Some(arg_value) = positional_args.get(matcher.subcommands.len() + *idx) else {
                    break;
                };
                found_args.push(arg_value.to_string());
            }
            if found_args.len() == matcher.found_positional_args.len() {
                return Some((matcher.to_partial_match)(found_args));
            }
        }

        None
    }
}

#[derive(Debug)]
struct InvalidArgMatcher {
    pub subcommands: Vec<&'static str>,
    pub found_positional_args: Vec<&'static str>,
    pub missing_positional_arg: &'static str,
    pub to_partial_match: fn(Vec<String>) -> GolemCliCommandPartialMatch,
}

#[allow(clippy::large_enum_variant)]
pub enum GolemCliCommandParseResult {
    FullMatch(GolemCliCommand),
    ErrorWithPartialMatch {
        error: clap::Error,
        fallback_command: GolemCliFallbackCommand,
        partial_match: GolemCliCommandPartialMatch,
    },
    Error {
        error: clap::Error,
        fallback_command: GolemCliFallbackCommand,
    },
}

#[derive(Debug)]
pub enum GolemCliCommandPartialMatch {
    AppHelp,
    AppMissingSubcommandHelp,
    ComponentHelp,
    ComponentMissingSubcommandHelp,
    AgentHelp,
    AgentInvokeMissingFunctionName { agent_id: RawAgentId },
    AgentInvokeMissingAgentName,
    ProfileSwitchMissingProfileName,
}

#[derive(Debug, Subcommand)]
pub enum GolemCliSubcommand {
    // App scoped root commands---------------------------------------------------------------------
    /// Create a new application, component, or agent
    #[command(after_help = crate::command_examples::NEW)]
    New {
        /// Application folder path where the new application should be created, use `.` for the current directory or for an existing application
        application_path: Option<PathBuf>,
        /// Optional application name, defaults to the folder name (if that is a valid application name)
        #[arg(long)]
        application_name: Option<ApplicationName>,
        /// Optional existing or new component name. By default reuses the
        /// matching existing component if present, otherwise generates a name
        /// from the application name + the language inferred from `--template`
        /// (templates carry a language tag, see `golem-cli templates`).
        #[arg(long)]
        component_name: Option<ComponentName>,
        /// Optional template names to apply. In non-interactive mode at least
        /// one template must be specified. List available templates with:
        ///   `golem-cli templates`
        /// Or filter by language:
        ///   `golem-cli templates rust`
        #[arg(long)]
        template: Vec<AppTemplateName>,
    },
    /// List or search application templates
    #[command(after_help = crate::command_examples::TEMPLATES)]
    Templates {
        /// Optional filter for language or template name
        filter: Option<String>,
    },
    /// Build all or selected components in the application.
    ///
    /// Bridge generation for remote tool releases reads metadata through the selected
    /// environment. Required automatic grant changes are shown for confirmation and committed
    /// as a separate setup step before the local build continues.
    #[command(after_help = crate::command_examples::BUILD)]
    Build {
        #[command(flatten)]
        component_name: OptionalComponentNames,
        #[command(flatten)]
        build: BuildArgs,
    },
    /// Work with local Golem packages
    Package {
        #[command(subcommand)]
        subcommand: PackageSubcommand,
    },
    /// Install and pin a package without running its code
    Install {
        /// Archive path, HTTP(S) URL, or oci:// registry reference
        source: String,
        /// Replace the bundled OCI signer trust store with this PEM public key file
        #[arg(long, value_name = "PATH")]
        trust_store: Option<PathBuf>,
    },
    /// Preview a package's OCI manifest digest and omitted exports without contacting a server
    Publish {
        /// Compute the digest locally without saving an archive or publishing it
        #[arg(long, required = true)]
        dry_run: bool,
    },
    /// Generate Bridge SDK(s) for the selected agent(s).
    ///
    /// A "Bridge SDK" is generated, language-specific client code that wraps
    /// an agent type's interface as a typed library so other components in
    /// the same application can call that agent without dealing with raw
    /// invocations. During `golem-cli build` the `gen-bridge` step generates
    /// these into per-component temporary directories that are then linked
    /// into dependent components automatically.
    ///
    /// Use this command directly when you want a copy of the Bridge SDK into
    /// a chosen `--output-dir` (e.g. to commit it into another project or to
    /// inspect the generated source).
    #[command(after_help = crate::command_examples::GENERATE_BRIDGE)]
    GenerateBridge {
        /// Selects the target language for the generated Bridge SDK, defaults
        /// to the agent's language.
        #[clap(long)]
        language: Option<GuestLanguage>,
        /// Optional filter for component names; can be defined multiple times
        #[clap(long)]
        component_name: Vec<ComponentName>,
        /// Optional filter for actor type names; can be defined multiple times
        #[clap(
            long = "actor-type-name",
            alias = "agent-type-name",
            value_name = "ACTOR_TYPE_NAME"
        )]
        agent_type_name: Vec<AgentTypeName>,
        /// Optional output directory for the generated SDK. When not
        /// specified, generated code is written to per-component temporary
        /// directories under the application's working directory and is
        /// consumed automatically by dependent components during `build`. When
        /// specified, the generated SDK is written there instead, intended
        /// for manual inspection or for vendoring into another project.
        #[clap(long)]
        output_dir: Option<PathBuf>,
        /// Adds derives to matching final Rust type names (`<regex>=Trait,Trait`).
        #[clap(long)]
        derive_rule: Vec<String>,
        /// Adds a Cargo TOML dependency assignment to generated Rust crates.
        #[clap(long)]
        rust_dependency: Vec<String>,
    },
    /// Start REPL for a selected component. This is an interactive command; the global `--format` flag is ignored.
    #[command(after_help = crate::command_examples::REPL)]
    Repl {
        /// Select the REPL language. Currently only TypeScript is supported.
        #[arg(long)]
        language: Option<ReplLanguage>,
        #[command(flatten)]
        component_name: OptionalComponentName,
        /// Optional component revision to use, defaults to current deployed component revision
        revision: Option<ComponentRevision>,
        #[command(flatten)]
        post_deploy_args: Option<PostDeployArgs>,
        /// Optional TypeScript script to run; when defined the REPL executes
        /// the script and exits. The script is evaluated in the same global
        /// scope as the interactive REPL: all Bridge SDK agent client classes
        /// (e.g. `CounterAgent`) are pre-imported. Mutually exclusive with
        /// `--script-file`.
        #[clap(long, short, conflicts_with_all = ["script_file"])]
        script: Option<String>,
        /// Path to a TypeScript script file to run; when defined the REPL
        /// executes the script and exits. The script is evaluated in the same
        /// global scope as the interactive REPL: all Bridge SDK agent client
        /// classes (e.g. `CounterAgent`) are pre-imported. Mutually exclusive
        /// with `--script`.
        #[clap(long, conflicts_with_all = ["script"])]
        script_file: Option<PathBuf>,
        /// Do not stream logs from the invoked agents. Can also be toggled at
        /// runtime with the REPL command `.stream-logs on|off`
        /// (or `:stream-logs on|off`). Use `.help` (or `:help`) inside the
        /// REPL to list all built-in commands.
        #[clap(long)]
        disable_stream: bool,
        /// Disables automatic importing of Bridge SDK clients. The Bridge SDK
        /// clients are typed TypeScript classes generated from each
        /// component's agent type interfaces; by default they are added to the
        /// REPL's global scope so you can call them directly (e.g.
        /// `await CounterAgent.get("c1")`). Pass this flag to start with an
        /// empty scope and import them yourself.
        #[clap(long)]
        disable_auto_imports: bool,
    },
    /// Open a command prompt on an existing agent through its bound bash tool. This is an
    /// interactive command; the global `--format` flag is ignored.
    ///
    /// `deploy` binds the bash tool to every agent type, with access to the agent's files,
    /// unless the environment leaves it out of `tools.defaults` in the application manifest or
    /// the manifest declares `tools.bash` itself.
    ///
    /// Each command is one call of the tool's `run` operation in a fresh shell: variables,
    /// functions, aliases, options and `$?` do not carry over. Only the directory a command ended
    /// in does; it is passed as `--cwd` to the next one. Anything that must last belongs in the
    /// agent's files. Waiting at the prompt holds no invocation open on the agent.
    ///
    /// With colours on, the prompt shows the agent's status, type and name, the directory, the
    /// git branch and the last result as coloured blocks. It continues unfinished input on a new line, completes command names and paths
    /// on the agent with Tab, and keeps a history per agent. `help` explains the session and
    /// `tools` lists the tools bound to the agent. Leave with `exit`, `exit N` or Ctrl+D.
    /// Ctrl+C clears the line. While a command runs it stops the command, when the tool's `run`
    /// has an optional input stream. With a tool whose `run` has none, such as the built-in bash
    /// tool, it stops waiting for the command, which keeps running on the agent unless it was
    /// still queued.
    ///
    /// An AI coding agent at the terminal gets a plain session instead: a one-line prompt, no
    /// colours, no editing keys and nothing drawn while a command runs.
    ///
    /// When stdin is not a terminal, commands are read from it and no prompt is printed. A
    /// command is as many lines as bash needs for it, so an `if`, a loop or a here-document runs
    /// as one command. Each command has its own shell: only a command that is just `exit` or
    /// `exit N` ends the session.
    #[command(after_help = crate::command_examples::SSH)]
    Ssh {
        /// The existing actor, in the same forms `function invoke --actor` accepts
        agent_id: RawAgentId,
        /// Run this script once and exit with its status instead of opening a prompt. Its stdout
        /// and stderr are passed through unchanged; status 255 means it did not run, or that its
        /// outcome is unknown. The value is always the script, even when it starts with `-`.
        #[arg(
            short = 'c',
            long = "command",
            value_name = "SCRIPT",
            allow_hyphen_values = true
        )]
        command: Option<String>,
        /// The function binding to use; any function whose `run` operation matches bash's works
        #[arg(
            long = "function",
            alias = "tool",
            value_name = "NAME",
            default_value = "bash"
        )]
        tool: ToolName,
        /// The directory the first command starts in; defaults to the agent's starting directory
        #[arg(long, value_name = "DIR")]
        cwd: Option<String>,
        /// Seconds each command may run before the tool stops it; defaults to the tool's limit
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u32>,
    },
    /// Deploy application
    #[command(after_help = crate::command_examples::DEPLOY)]
    Deploy {
        /// Only plan deployment, but apply no changes to the staging area or
        /// the environment.
        ///
        /// In `--format text` (default) the plan is printed as a
        /// human-readable diff of what would change in the target environment
        /// (components, agents, deployments, secrets, retry policies, resource
        /// definitions, API objects). The text format is intended for human
        /// review and is not stable.
        ///
        /// In `--format json/yaml/toon`, `deploy` may emit multiple structured
        /// documents. Depending on the plan, stdout can contain
        /// `deploy.diff`, `deploy.plan`, `deploy.environment-setup-plan`,
        /// and/or `deploy.environment-tool-grants`, followed by a final
        /// `deploy` success document. Parse stdout as a sequence of documents
        /// and branch on `$type`; do not assume every possible document
        /// appears.
        #[arg(long, conflicts_with_all = ["stage", "approve_staging_steps"])]
        plan: bool,
        /// Only plan and stage changes, but do not apply them to the environment; used for testing
        #[arg(long, hide=true, conflicts_with_all = ["version", "revision", "plan"])]
        stage: bool,
        /// Ask for approval for every staging step; used for testing
        #[arg(long, hide=true, conflicts_with_all = ["version", "revision", "plan"])]
        approve_staging_steps: bool,
        /// Show the full deployment and environment setup diff instead of only changed entries
        #[arg(long)]
        full_diff: bool,
        /// Roll the environment back to the deployment with this user-supplied
        /// version label. Versions are user-defined strings attached to
        /// deployments; if more than one deployment shares the same version,
        /// this command will refuse and ask you to use `--revision` instead.
        /// If no deployment has the given version, the available deployments
        /// are listed. Mutually exclusive with `--revision`.
        #[arg(long, conflicts_with_all = ["force_build", "revision", "stage", "approve_staging_steps"])]
        version: Option<String>,
        /// Roll the environment back to the deployment with this revision id.
        /// Revisions are server-assigned monotonically increasing integers and
        /// are unique per environment. Prefer `--revision` when scripting,
        /// since it is unambiguous; use `--version` for the user-friendly
        /// label set during a previous deploy. Mutually exclusive with
        /// `--version`.
        #[arg(long, conflicts_with_all = ["force_build", "version", "stage", "approve_staging_steps"])]
        revision: Option<DeploymentRevision>,
        #[command(flatten)]
        force_build: ForceBuildArg,
        #[command(flatten)]
        post_deploy_args: PostDeployArgs,
        /// Internal flag for REPL reload
        #[arg(long, hide = true)]
        repl_bridge_sdk_target: Option<GuestLanguage>,
    },
    /// DESTRUCTIVE: Removes all build artifacts under the application's working directories. Source files are not affected.
    #[command(after_help = crate::command_examples::CLEAN)]
    Clean {
        #[command(flatten)]
        component_name: OptionalComponentNames,
    },
    /// Try to automatically update all existing actors of the application to the current version
    #[command(name = "update-actors", alias = "update-agents", after_help = crate::command_examples::UPDATE_AGENTS)]
    UpdateAgents {
        #[command(flatten)]
        component_name: OptionalComponentNames,
        /// Update mode - auto or manual, defaults to "auto"
        #[arg(long, short, default_value = "auto")]
        update_mode: AgentUpdateMode,
        /// Await the update to be completed
        #[arg(long, default_value_t = false)]
        r#await: bool,
        /// Do not wake up suspended agents, the update will be applied next time the agent wakes up
        #[arg(long, default_value_t = false)]
        disable_wakeup: bool,
    },
    /// Redeploy all actors of the application using the current version
    #[command(name = "redeploy-actors", alias = "redeploy-agents", after_help = crate::command_examples::REDEPLOY_AGENTS)]
    RedeployAgents {
        #[command(flatten)]
        component_name: OptionalComponentNames,
    },
    // Other entities ------------------------------------------------------------------------------
    /// Execute custom application-defined commands.
    ///
    /// Custom commands are declared in the application's `golem.yaml` under
    /// the `customCommands:` section. Each entry maps a command name to a
    /// shell snippet that runs in the application's working directory; they
    /// are typically used as project-specific shortcuts (e.g. `db:reset`,
    /// `lint`). Run `golem-cli exec --help` from inside an application
    /// directory to see the list of available commands for that application.
    #[command(after_help = crate::command_examples::EXEC)]
    Exec {
        #[clap(subcommand)]
        subcommand: ExecSubcommand,
    },
    /// Manage environments
    Environment {
        #[clap(subcommand)]
        subcommand: EnvironmentSubcommand,
    },
    /// Manage functions
    #[command(name = "function", alias = "tool")]
    Tool {
        #[clap(subcommand)]
        subcommand: ToolSubcommand,
    },
    /// Manage components
    Component {
        #[clap(subcommand)]
        subcommand: ComponentSubcommand,
    },
    /// Invoke and manage actors
    #[command(name = "actor", alias = "agent", after_help = crate::command_glossary::AGENT_GROUP_AFTER)]
    Agent {
        #[clap(subcommand)]
        subcommand: AgentSubcommand,
    },
    /// Inspect and cancel agent invocations
    Invocation {
        #[clap(subcommand)]
        subcommand: InvocationSubcommand,
    },
    /// Manage deployed actor types
    #[command(name = "actor-type", alias = "agent-type")]
    AgentType {
        #[clap(subcommand)]
        subcommand: AgentTypeSubcommand,
    },
    /// Manage API gateway objects
    Api {
        #[clap(subcommand)]
        subcommand: ApiSubcommand,
    },
    /// Manage plugins
    Plugin {
        #[clap(subcommand)]
        subcommand: PluginSubcommand,
    },
    /// Manage global CLI profiles
    Profile {
        #[clap(subcommand)]
        subcommand: ProfileSubcommand,
    },
    /// Run and manage the local Golem server
    #[cfg(feature = "server-commands")]
    Server {
        #[clap(subcommand)]
        subcommand: ServerSubcommand,
    },
    /// Manage Golem accounts
    Account {
        #[clap(subcommand)]
        subcommand: AccountSubcommand,
    },
    /// Manage Golem API tokens
    ApiToken {
        #[clap(subcommand)]
        subcommand: ApiTokenSubcommand,
    },
    /// Manage permission cards
    Card {
        #[clap(subcommand)]
        subcommand: CardSubcommand,
    },
    /// Manage secrets
    Secret {
        #[clap(subcommand)]
        subcommand: SecretSubcommand,
    },
    /// Inspect static config resolved from local manifests and built owner schemas
    Config {
        #[clap(subcommand)]
        subcommand: ConfigSubcommand,
    },
    /// Manage retry policies
    RetryPolicy {
        #[clap(subcommand)]
        subcommand: RetryPolicySubcommand,
    },
    /// Manage the environment's volume catalog
    ///
    /// With a manifest environment, volume commands can create a missing application or
    /// environment without a deployment. Qualified environment references only look up
    /// existing records.
    Volume {
        #[clap(subcommand)]
        subcommand: VolumeSubcommand,
    },
    /// Manage quota resource definitions
    Resource {
        #[clap(subcommand)]
        subcommand: ResourceDefinitionSubcommand,
    },
    /// Serve Golem management over the Model Context Protocol (MCP)
    Mcp {
        #[clap(subcommand)]
        subcommand: McpSubcommand,
    },
    /// Print the structured CLI output JSON schema to stdout
    #[command(after_help = crate::command_examples::OUTPUT_SCHEMA)]
    OutputSchema {
        /// List known structured output type names as a compact JSON array
        #[arg(long, conflicts_with = "output_type")]
        types: bool,
        /// Print a pruned schema for this output type. Can be repeated.
        #[arg(long = "type", value_name = "TYPE")]
        output_type: Vec<String>,
    },
    /// Generate shell completion. The completion script is written to stdout
    /// as plain text; the global `--format` flag is ignored. Redirect the
    /// output into your shell's completions location (or `source` it from
    /// your shell init file). See examples below.
    #[command(after_help = crate::command_examples::COMPLETION)]
    Completion {
        /// Select shell
        shell: clap_complete::Shell,
    },
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum PackageSubcommand {
    /// Pack the application's built components into a local OCI archive
    ///
    /// HTTP API and MCP deployments are omitted and reported by kind and domain.
    Pack {
        /// Destination tar file
        #[arg(short, long, default_value = "golem-package.tar")]
        output: PathBuf,
    },
}

pub mod shared_args {
    use crate::model::agent::{AgentUpdateMode, RawAgentId};
    use crate::model::app::AppBuildStep;
    use crate::model::language::GuestLanguage;
    use clap::Args;
    use golem_common::model::account::AccountId;
    use golem_common::model::component::ComponentName;

    pub type ComponentTemplateName = String;
    pub type NewAgentArgument = String;
    pub type AgentFunctionArgument = String;
    pub type AgentFunctionName = String;

    #[derive(Debug, Args)]
    pub struct OptionalComponentName {
        // DO NOT ADD EMPTY LINES TO THE DOC COMMENT
        /// Optional component name, if not specified, component is selected based on the current directory.
        #[arg(verbatim_doc_comment)]
        pub component_name: Option<ComponentName>,
    }

    #[derive(Debug, Args)]
    pub struct OptionalComponentNames {
        // DO NOT ADD EMPTY LINES TO THE DOC COMMENT
        /// Optional component names, if not specified, components are selected based on the current directory.
        #[arg(verbatim_doc_comment)]
        pub component_name: Vec<ComponentName>,
    }

    #[derive(Debug, Args)]
    pub struct LanguageArg {
        #[clap(long, short)]
        pub language: GuestLanguage,
    }

    #[derive(Debug, Args, Clone)]
    pub struct ForceBuildArg {
        /// When set to true will skip modification time based up-to-date checks, defaults to false
        #[clap(long, default_value = "false")]
        pub force_build: bool,
    }

    #[derive(Debug, Args)]
    pub struct BuildArgs {
        /// Select specific build step(s) to run. If omitted, all steps run in order.
        ///
        /// Steps:
        ///   check         Verify per-language build tool requirements (e.g.
        ///                 cargo, npm, scala-cli, moon are installed and the
        ///                 expected versions are available).
        ///   build         Run the per-language build for each selected
        ///                 component to produce its componentWasm artifact.
        ///   gen-bridge    Generate language-specific Bridge SDK client code
        ///                 from agent type interfaces, so other components in
        ///                 the application can call this component as a typed
        ///                 client.
        ///
        /// Mutually exclusive with `--skip-check`.
        #[clap(long, short, conflicts_with = "skip_check")]
        pub step: Vec<AppBuildStep>,
        /// Skip the `check` step (per-language build tool requirement checks).
        /// Useful when you know the toolchain is already set up and want a
        /// faster start. Mutually exclusive with `--step`.
        #[clap(long, default_value = "false", conflicts_with = "step")]
        pub skip_check: bool,
        /// Calculate and report gzip sizes of final components, reusing cached measurements when unchanged.
        #[arg(long)]
        pub gzip_size: bool,
        #[command(flatten)]
        pub force_build: ForceBuildArg,
        /// Internal flag for REPL reload
        #[arg(long, hide = true)]
        pub repl_bridge_sdk_target: Option<GuestLanguage>,
    }

    /// Options of the interactive oplog viewer.
    #[derive(Debug, Args)]
    pub struct OplogViewerArgs {
        /// Write the oplog into a self-contained interactive HTML viewer at the given path instead of printing it.
        /// The page embeds every selected entry; use `--serve` for very large oplogs.
        /// Structured formats still emit one output document per oplog entry.
        /// With `--obfuscate`, structured formats emit one header document, one document per entry and one coverage document.
        #[arg(long, value_name = "FILE", conflicts_with = "serve")]
        pub html: Option<std::path::PathBuf>,
        /// Serve the interactive oplog viewer on a local port. The viewer loads the oplog page by page
        /// through the API and supports server-side queries, so it works for oplogs of any size.
        /// Runs until interrupted.
        #[arg(long)]
        pub serve: bool,
        /// Port of the local viewer server. A free port is chosen when omitted.
        #[arg(long, requires = "serve")]
        pub port: Option<u16>,
        /// Open the generated page in the default browser. The served viewer opens automatically.
        #[arg(long, conflicts_with = "no_open")]
        pub open: bool,
        /// Do not open the served viewer in the default browser.
        #[arg(long, requires = "serve")]
        pub no_open: bool,
    }

    /// Options of the obfuscated oplog export.
    #[derive(Debug, Args)]
    pub struct OplogExportArgs {
        /// Export an obfuscated report: customer values become tokens. Tokens are equal only inside
        /// one export, because each CLI process draws a new random key. The report is for reading,
        /// not for replay. Agent IDs, the agent type name of the exported agent and fingerprints
        /// are shown in clear. A reader who knows the environment ID can test a guessed key of a
        /// keyed agent against its agent ID.
        #[arg(long)]
        pub obfuscate: bool,
        /// Show numbers, bools, datetimes, durations and the mantissa, scale and unit of quantities
        /// in clear. Never byte lists, discriminants, lengths or text.
        #[arg(long, requires = "obfuscate")]
        pub keep_scalars: bool,
        /// Show discriminants, presence, and list, map and byte lengths.
        #[arg(long, requires = "obfuscate")]
        pub keep_shape: bool,
        /// Keep the free text of error messages. It can contain any customer value.
        #[arg(long, requires = "obfuscate")]
        pub keep_error_text: bool,
        /// Read an entry that the oplog page omitted only when its size is at most N bytes. A
        /// larger entry stays omitted with its size.
        #[arg(
            long,
            value_name = "N",
            default_value_t = crate::oplog_export::export::DEFAULT_MAX_ENTRY_BYTES,
            requires = "export"
        )]
        pub max_entry_bytes: u64,
        /// Follow the agent calls that the oplog records, up to DEPTH calls deep (1 without a
        /// value). At each followed call, the export shows the invocation that the call started in
        /// the callee, nested at the call. Without `--obfuscate`, the report shows the values in
        /// clear.
        #[arg(
            long,
            num_args = 0..=1,
            default_missing_value = "1",
            require_equals = true,
            value_name = "DEPTH",
            conflicts_with_all = ["html", "serve"],
            hide = true
        )]
        pub follow_rpc: Option<u32>,
        /// The largest number of actors that `--follow-rpc` exports, the root included. Default: 20.
        #[arg(
            long = "max-actors",
            alias = "max-agents",
            value_name = "N",
            requires = "follow_rpc",
            value_parser = clap::value_parser!(u32).range(1..=100),
            hide = true
        )]
        pub max_agents: Option<u32>,
    }

    #[derive(Debug, Args)]
    pub struct AgentIdArgs {
        #[arg(
            help = crate::command_glossary::AGENT_ID_SHORT,
            long_help = crate::command_glossary::AGENT_ID_LONG,
            verbatim_doc_comment,
        )]
        pub agent_id: RawAgentId,
    }

    #[derive(Debug, Args)]
    pub struct StreamArgs {
        /// Hide log levels in text stream output. Structured formats still include the `level` field.
        #[clap(long)]
        pub stream_no_log_level: bool,
        /// Hide timestamps in text stream output. Structured formats still include the `timestamp` field.
        #[clap(long)]
        pub stream_no_timestamp: bool,
        /// Only show entries coming from the agent, suppressing invocation markers
        /// and stream status events. Does NOT change the process exit code: the exit
        /// code reflects whether the invocation could be placed and (for non-`--trigger`
        /// calls) completed at the protocol level. A function-level error returned by
        /// the agent itself is reported in the result payload, not in the exit code.
        #[clap(long)]
        pub logs_only: bool,
    }

    #[derive(Debug, Args, Clone)]
    #[group(id = "post_deploy_action", multiple = false)]
    pub struct PostDeployArgs {
        /// Update existing actors with auto or manual update mode. Mutually exclusive with `--redeploy-actors` and `--reset`.
        #[clap(
            long = "update-actors",
            alias = "update-agents",
            value_name = "UPDATE_MODE",
            short,
            group = "post_deploy_action"
        )]
        pub update_agents: Option<AgentUpdateMode>,
        /// DESTRUCTIVE: Deletes and recreates existing actors, losing their state. This action is irreversible. Mutually exclusive with `--update-actors` and `--reset`.
        #[clap(
            long = "redeploy-actors",
            alias = "redeploy-agents",
            group = "post_deploy_action"
        )]
        pub redeploy_agents: bool,
        /// DESTRUCTIVE: Deploys, then deletes existing agents of the deployed components. All state of these agents is lost. The environment is retained: domains, HTTP and MCP deployments, secrets, retry policies, and plugins are not cleared. Deployment can still update these resources, including replacing incompatible agent secrets. This action is irreversible. Mutually exclusive with `--update-actors` and `--redeploy-actors`.
        #[clap(long, short, group = "post_deploy_action")]
        pub reset: bool,
    }

    impl PostDeployArgs {
        fn effective_action(&self, env_args: &PostDeployArgs) -> PostDeployAction {
            if let Some(update_mode) = self.update_agents {
                PostDeployAction::Update(update_mode)
            } else if self.reset {
                PostDeployAction::Reset
            } else if self.redeploy_agents {
                PostDeployAction::Redeploy
            } else if let Some(update_mode) = env_args.update_agents {
                PostDeployAction::Update(update_mode)
            } else if env_args.reset {
                PostDeployAction::Reset
            } else if env_args.redeploy_agents {
                PostDeployAction::Redeploy
            } else {
                PostDeployAction::None
            }
        }

        pub fn is_any_set(&self, env_args: &PostDeployArgs) -> bool {
            !matches!(self.effective_action(env_args), PostDeployAction::None)
        }

        pub fn none() -> Self {
            PostDeployArgs {
                update_agents: None,
                redeploy_agents: false,
                reset: false,
            }
        }

        pub fn delete_agents(&self, env_args: &PostDeployArgs) -> bool {
            matches!(self.effective_action(env_args), PostDeployAction::Reset)
        }

        pub fn allow_incompatible_changes(&self, env_args: &PostDeployArgs) -> bool {
            matches!(self.effective_action(env_args), PostDeployAction::Reset)
        }

        pub fn update_agents_mode(&self, env_args: &PostDeployArgs) -> Option<AgentUpdateMode> {
            match self.effective_action(env_args) {
                PostDeployAction::Update(update_mode) => Some(update_mode),
                _ => None,
            }
        }

        pub fn redeploy_agents(&self, env_args: &PostDeployArgs) -> bool {
            matches!(self.effective_action(env_args), PostDeployAction::Redeploy)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PostDeployAction {
        None,
        Update(AgentUpdateMode),
        Redeploy,
        Reset,
    }

    #[derive(Debug, Args)]
    pub struct AccountScopeOptionalArgs {
        /// Account email
        #[arg(long, conflicts_with = "account_id")]
        pub account: Option<String>,
        /// Account ID
        #[arg(long, conflicts_with = "account")]
        pub account_id: Option<AccountId>,
    }

    impl AccountScopeOptionalArgs {
        pub fn is_explicit(&self) -> bool {
            self.account.is_some() || self.account_id.is_some()
        }
    }
}

pub mod exec {
    use clap::Subcommand;

    #[derive(Debug, Subcommand)]
    pub enum ExecSubcommand {
        /// Execute custom, application manifest specified command
        #[clap(external_subcommand)]
        CustomCommand(Vec<String>),
    }
}

pub mod environment {
    use clap::Subcommand;

    #[derive(Debug, Subcommand)]
    pub enum EnvironmentSubcommand {
        /// Reconcile the server-side environment's "deployment options" with
        /// the values declared in the application manifest's
        /// `environments.<env>.deployment:` block.
        ///
        /// Deployment options are environment-level policy flags applied during
        /// `deploy`. The currently synced fields are:
        ///   - `compatibilityCheck` - enforce backward-compatible component upgrades.
        ///   - `toolCompatibilityMode` - tool middleware comparison mode for new deployments.
        ///   - `versionCheck` - enforce monotonic component version bumps.
        ///   - `securityOverrides` - environment-level security overrides (e.g. allowed signing keys).
        ///
        /// Behavior:
        ///   - The command only operates on the environment selected by the
        ///     manifest in the current working directory.
        ///   - It computes a diff between manifest values and server values.
        ///     If they already match, nothing is changed and the command exits
        ///     with `up to date`.
        ///   - If they differ, the diff is shown and you are interactively
        ///     prompted to apply. Pass the global `-Y/--yes` to skip the prompt
        ///     and apply non-interactively.
        ///   - There is no separate dry-run flag: running without `-Y/--yes`
        ///     in a TTY effectively gives you a dry-run because the diff is
        ///     printed before the prompt.
        #[command(after_help = crate::command_examples::ENVIRONMENT_SYNC_DEPLOYMENT_OPTIONS)]
        SyncDeploymentOptions,
        /// List application environments on the current server
        #[command(after_help = crate::command_examples::ENVIRONMENT_LIST)]
        List,
    }
}

pub mod tool {
    use crate::model::agent::RawAgentId;
    use clap::{ArgGroup, Args, Subcommand};
    use golem_common::base_model::account::{AccountEmail, AccountId};
    use golem_common::base_model::environment_tool_grant::EnvironmentToolGrantId;
    use golem_common::base_model::environment_tool_middleware_grant::EnvironmentToolMiddlewareGrantId;
    use golem_common::base_model::tool::ToolName;
    use golem_common::base_model::tool_middleware::ToolMiddlewareName;
    use golem_common::base_model::tool_middleware_release::ToolMiddlewareReleaseId;
    use golem_common::base_model::tool_release::ToolReleaseId;
    use golem_common::model::IdempotencyKey;
    use jiff::Timestamp;

    #[derive(Debug, Subcommand)]
    pub enum ToolSubcommand {
        /// List tools in the selected environment's current deployment
        #[command(after_help = crate::command_examples::TOOL_LIST)]
        List,
        /// Get a tool from the selected environment's current deployment
        #[command(after_help = crate::command_examples::TOOL_GET)]
        Get {
            /// Deployed tool name
            tool_name: ToolName,
        },
        /// Invoke a deployed native external tool
        Invoke(ToolInvokeArgs),
        /// Manage published tool releases
        Release {
            #[command(subcommand)]
            subcommand: ToolReleaseSubcommand,
        },
        /// Manage tool grants for the selected environment
        Grant {
            #[command(subcommand)]
            subcommand: ToolGrantSubcommand,
        },
        /// Manage tool middleware in a separate namespace
        Middleware {
            #[command(subcommand)]
            subcommand: ToolMiddlewareSubcommand,
        },
    }

    #[derive(Debug, Subcommand)]
    pub enum ToolMiddlewareSubcommand {
        /// List tool middleware in the selected environment's current deployment
        #[command(after_help = crate::command_examples::TOOL_MIDDLEWARE_LIST)]
        List,
        /// Get deployed tool middleware by name
        #[command(after_help = crate::command_examples::TOOL_MIDDLEWARE_GET)]
        Get {
            /// Deployed tool middleware name
            middleware_name: ToolMiddlewareName,
        },
        /// Manage published tool middleware releases
        Release {
            #[command(subcommand)]
            subcommand: ToolMiddlewareReleaseSubcommand,
        },
        /// Manage tool middleware grants for the selected environment
        Grant {
            #[command(subcommand)]
            subcommand: ToolMiddlewareGrantSubcommand,
        },
    }

    #[derive(Debug, Subcommand)]
    pub enum ToolMiddlewareGrantSubcommand {
        /// Grant a published tool middleware release to the selected environment
        #[command(after_help = crate::command_examples::TOOL_MIDDLEWARE_GRANT_CREATE)]
        Create(ToolMiddlewareGrantCreateArgs),
        /// List active tool middleware grants in the selected environment
        #[command(after_help = crate::command_examples::TOOL_MIDDLEWARE_GRANT_LIST)]
        List,
        /// Get an active tool middleware grant
        Get {
            /// Environment tool middleware grant ID
            grant_id: EnvironmentToolMiddlewareGrantId,
        },
        /// Delete a tool middleware grant
        Delete {
            /// Environment tool middleware grant ID
            grant_id: EnvironmentToolMiddlewareGrantId,
        },
        /// Restore a deleted tool middleware grant
        Restore {
            /// Environment tool middleware grant ID
            grant_id: EnvironmentToolMiddlewareGrantId,
        },
    }

    #[derive(Debug, Args)]
    #[command(group(ArgGroup::new("release").required(true).multiple(false).args(["release_id", "account"])))]
    pub struct ToolMiddlewareGrantCreateArgs {
        /// Published tool middleware release ID
        #[arg(long)]
        pub release_id: Option<ToolMiddlewareReleaseId>,
        /// Publisher account email
        #[arg(long, requires_all = ["name", "version"])]
        pub account: Option<AccountEmail>,
        /// Published tool middleware name
        #[arg(long, requires_all = ["account", "version"])]
        pub name: Option<ToolMiddlewareName>,
        /// Published tool middleware version
        #[arg(long, requires_all = ["account", "name"])]
        pub version: Option<String>,
    }

    #[derive(Debug, Subcommand)]
    pub enum ToolMiddlewareReleaseSubcommand {
        /// List tool middleware releases owned by an account
        List {
            /// Account ID; defaults to the authenticated account
            #[arg(long)]
            account_id: Option<AccountId>,
        },
        /// Get a tool middleware release
        Get {
            /// Published tool middleware release ID
            release_id: ToolMiddlewareReleaseId,
        },
        /// Make a release unavailable for new deployments and new grants
        DePublish {
            /// Published tool middleware release ID
            release_id: ToolMiddlewareReleaseId,
        },
        /// Restore a de-published tool middleware release
        Restore {
            /// Published tool middleware release ID
            release_id: ToolMiddlewareReleaseId,
        },
    }

    #[derive(Debug, Args)]
    pub struct ToolInvokeArgs {
        /// Existing actor to host the invocation; omit for a standalone invocation
        #[arg(long = "actor", alias = "agent", value_name = "ACTOR")]
        pub agent: Option<RawAgentId>,
        /// Deployed tool name
        pub tool_name: ToolName,
        /// Tool subcommands, arguments and options after `--`; use `-- --help` for tool help
        #[arg(last = true, value_name = "TOOL_ARGUMENT")]
        pub tool_args: Vec<String>,
        /// Read raw tool stdin from this file; use `-` for process stdin
        #[arg(long, value_name = "PATH")]
        pub stdin: Option<std::path::PathBuf>,
        /// Request raw tool stdout
        #[arg(long)]
        pub stdout: bool,
        /// Write raw stdout to a file instead of process stdout
        #[arg(long, requires = "stdout")]
        pub output: Option<std::path::PathBuf>,
        /// Request raw tool stderr
        #[arg(long)]
        pub stderr: bool,
        /// Write raw stderr to a file instead of process stderr
        #[arg(long, requires = "stderr")]
        pub stderr_output: Option<std::path::PathBuf>,
        /// Enqueue without waiting
        #[arg(long, conflicts_with_all = ["stdin", "stdout", "output", "stderr", "stderr_output"])]
        pub trigger: bool,
        /// Schedule execution at an RFC 3339 timestamp
        #[arg(long, requires = "trigger", conflicts_with_all = ["stdin", "stdout", "output", "stderr", "stderr_output"])]
        pub schedule_at: Option<Timestamp>,
        /// Idempotency key; `-` generates a fresh key
        #[arg(long, short)]
        pub idempotency_key: Option<IdempotencyKey>,
    }

    #[derive(Debug, Subcommand)]
    pub enum ToolGrantSubcommand {
        /// Grant a published tool release to the selected environment
        #[command(after_help = crate::command_examples::TOOL_GRANT_CREATE)]
        Create(ToolGrantCreateArgs),
        /// List active tool grants in the selected environment
        #[command(after_help = crate::command_examples::TOOL_GRANT_LIST)]
        List,
        /// Get an active tool grant
        #[command(after_help = crate::command_examples::TOOL_GRANT_GET)]
        Get {
            /// Environment tool grant ID
            grant_id: EnvironmentToolGrantId,
        },
        /// Delete a tool grant
        #[command(after_help = crate::command_examples::TOOL_GRANT_DELETE)]
        Delete {
            /// Environment tool grant ID
            grant_id: EnvironmentToolGrantId,
        },
        /// Restore a deleted tool grant
        #[command(after_help = crate::command_examples::TOOL_GRANT_RESTORE)]
        Restore {
            /// Environment tool grant ID
            grant_id: EnvironmentToolGrantId,
        },
    }

    #[derive(Debug, Args)]
    #[command(group(ArgGroup::new("release").required(true).multiple(false).args(["release_id", "account"])))]
    pub struct ToolGrantCreateArgs {
        /// Published tool release ID
        #[arg(long)]
        pub release_id: Option<ToolReleaseId>,
        /// Publisher account email
        #[arg(long, requires_all = ["name", "version"])]
        pub account: Option<AccountEmail>,
        /// Published tool name
        #[arg(long, requires_all = ["account", "version"])]
        pub name: Option<ToolName>,
        /// Published tool version
        #[arg(long, requires_all = ["account", "name"])]
        pub version: Option<String>,
    }

    #[derive(Debug, Subcommand)]
    pub enum ToolReleaseSubcommand {
        /// List tool releases owned by an account
        #[command(after_help = crate::command_examples::TOOL_RELEASE_LIST)]
        List {
            /// Account ID; defaults to the authenticated account
            #[arg(long)]
            account_id: Option<AccountId>,
        },
        /// Get a tool release
        #[command(after_help = crate::command_examples::TOOL_RELEASE_GET)]
        Get {
            /// Published tool release ID
            release_id: ToolReleaseId,
        },
        /// Make a release unavailable for new deployments and new grants
        #[command(after_help = crate::command_examples::TOOL_RELEASE_DE_PUBLISH)]
        DePublish {
            /// Published tool release ID
            release_id: ToolReleaseId,
        },
        /// Restore a de-published release
        #[command(after_help = crate::command_examples::TOOL_RELEASE_RESTORE)]
        Restore {
            /// Published tool release ID
            release_id: ToolReleaseId,
        },
    }
}

pub mod component {
    use crate::command::shared_args::{OptionalComponentName, OptionalComponentNames};
    use crate::model::agent::AgentUpdateMode;
    use clap::Subcommand;
    use golem_common::model::component::ComponentRevision;

    #[derive(Debug, Subcommand)]
    pub enum ComponentSubcommand {
        /// List deployed component versions' metadata
        #[command(after_help = crate::command_examples::COMPONENT_LIST)]
        List,
        /// Get the current or selected revision of deployed component metadata
        #[command(after_help = crate::command_examples::COMPONENT_GET)]
        Get {
            #[command(flatten)]
            component_name: OptionalComponentName,
            /// Optional component revision to get
            revision: Option<ComponentRevision>,
        },
        /// Try to automatically update all existing actors of the selected component to the current version
        #[command(name = "update-actors", alias = "update-agents", after_help = crate::command_examples::COMPONENT_UPDATE_AGENTS)]
        UpdateAgents {
            #[command(flatten)]
            component_name: OptionalComponentName,
            /// Agent update mode - auto or manual, defaults to "auto"
            #[arg(long, short, default_value_t = AgentUpdateMode::Automatic)]
            update_mode: AgentUpdateMode,
            /// Await the update to be completed
            #[arg(long, default_value_t = false)]
            r#await: bool,
            /// Do not wake up suspended agents, the update will be applied next time the agent wakes up
            #[arg(long, default_value_t = false)]
            disable_wakeup: bool,
        },
        /// Redeploy all actors of the selected component using the current version
        #[command(name = "redeploy-actors", alias = "redeploy-agents", after_help = crate::command_examples::COMPONENT_REDEPLOY_AGENTS)]
        RedeployAgents {
            #[command(flatten)]
            component_name: OptionalComponentName,
        },
        /// Show component manifest properties with source trace
        #[command(after_help = crate::command_examples::COMPONENT_MANIFEST_TRACE)]
        ManifestTrace {
            #[command(flatten)]
            component_name: OptionalComponentNames,
            /// Build the selected components and resolve static config using their schemas and
            /// code defaults. Up-to-date components are not rebuilt. Does not inspect deployed state.
            #[clap(long, default_value = "false")]
            build: bool,
        },
    }
}

pub mod worker {
    use crate::args::parse_agent_config;
    use crate::args::parse_cursor;
    use crate::args::parse_key_val;
    use crate::command::shared_args::{
        AgentFunctionArgument, AgentFunctionName, AgentIdArgs, OplogExportArgs, OplogViewerArgs,
        PostDeployArgs, StreamArgs,
    };
    use crate::model::agent::{AgentListCursor, AgentListMode, AgentUpdateMode, RawAgentId};
    use crate::oplog_diff::{DiffAlignment, DiffCursor};
    use clap::{Subcommand, ValueEnum};
    use golem_common::model::IdempotencyKey;
    use golem_common::model::agent::AgentConfigEntryDto;
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::component::{ComponentName, ComponentRevision};
    use golem_common::model::oplog::OplogCursor;
    use jiff::Timestamp;
    use uuid::Uuid;

    #[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
    pub enum InvocationStdinFormat {
        Value,
        Raw,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
    pub enum InvocationStdoutFormat {
        Value,
        Raw,
    }

    #[derive(Debug, Subcommand)]
    pub enum AgentSubcommand {
        /// Create an agent. Without `--keyed`, each call creates a new agent without a key.
        #[command(after_help = crate::command_examples::AGENT_CREATE)]
        Create {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Create the keyed agent of the constructor parameters. Fails when the keyed agent
            /// already exists.
            #[clap(long)]
            keyed: bool,
            /// Idempotency key of the create. A create retried with the same key returns the
            /// agent of the first create.
            #[clap(long, short)]
            idempotency_key: Option<IdempotencyKey>,
            /// Environment variables visible for the agent
            #[arg(short, long, value_parser = parse_key_val, value_name = "ENV=VAL")]
            env: Vec<(String, String)>,
            /// Configuration to be provided to the agent.
            /// This parameter can be provided multiple times in the form --config ${DOT_SEPARATED_CONFIG_PATH}=${CONFIG_VALUE}.
            /// Only configuration declared by the agent can be provided. If a given config path is not provided, the default from the manifest
            /// (agents.*.config) is used. If neither value nor default is provided and the config is non-optional, creation
            /// of the agent will fail.
            #[arg(short, long, value_parser = parse_agent_config, verbatim_doc_comment)]
            config: Vec<AgentConfigEntryDto>,
        },
        /// Get the keyed agent of constructor parameters, and create it when it does not exist
        #[command(after_help = crate::command_examples::AGENT_UPSERT)]
        Upsert {
            #[command(flatten)]
            agent_id: AgentIdArgs,
        },
        /// Invoke (or enqueue invocation for) agent. Addressed by its key, the agent is created
        /// when it does not exist.
        #[command(after_help = crate::command_examples::AGENT_INVOKE)]
        Invoke {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Agent function name to invoke.
            ///
            /// Use the function name as defined in the agent's source language
            /// (e.g. `get_status` for Rust/MoonBit, `getStatus` for TypeScript/Scala).
            /// Fuzzy/kebab-case matching is also accepted (e.g. `get-status`).
            ///
            /// Discover available functions for an agent type with:
            ///   `golem-cli actor-type get <AGENT_TYPE>`
            function_name: AgentFunctionName,
            #[arg(
                help = crate::command_glossary::INVOKE_ARGS_SHORT,
                long_help = crate::command_glossary::INVOKE_ARGS_LONG,
                verbatim_doc_comment,
            )]
            arguments: Vec<AgentFunctionArgument>,
            /// Only trigger invocation and do not wait for it
            #[clap(long, short)]
            trigger: bool,
            /// Set idempotency key for the call. Use `-` for an auto-generated key.
            /// The effective key (whether explicit or auto-generated) is always echoed
            /// back: in `--format text` mode as a `Using ... idempotency key:` log
            /// line on stderr, and in `--format json/yaml/toon` mode as the
            /// `idempotencyKey` field of the result document on stdout.
            #[clap(long, short)]
            idempotency_key: Option<IdempotencyKey>,
            #[clap(long, short)]
            /// Disable live streaming the agent's standard output, error, and log channels
            no_stream: bool,
            #[command(flatten)]
            stream_args: StreamArgs,
            /// Framing used when `-` binds stdin to a direct stream parameter.
            /// `value` parses one source-language value per line; `raw` accepts
            /// only stream<binary> or stream<u8>.
            #[arg(long, value_enum, default_value = "value")]
            stdin_format: InvocationStdinFormat,
            /// Rendering used for invocation result streams. `raw` writes only
            /// bytes and requires one direct stream<binary> or stream<u8> result.
            #[arg(long, value_enum, default_value = "value")]
            stdout_format: InvocationStdoutFormat,
            /// Persist durable session identity and cursors for an explicit later resume.
            #[arg(long, value_name = "PATH", conflicts_with_all = ["resume_session", "takeover_session"])]
            save_session: Option<std::path::PathBuf>,
            /// Explicitly resume a detached durable invocation from a saved session file.
            #[arg(long, value_name = "PATH", conflicts_with_all = ["save_session", "takeover_session", "idempotency_key", "trigger"])]
            resume_session: Option<std::path::PathBuf>,
            /// Explicitly take over an attached durable invocation from a saved session file.
            #[arg(long, value_name = "PATH", conflicts_with_all = ["save_session", "resume_session", "idempotency_key", "trigger"])]
            takeover_session: Option<std::path::PathBuf>,
            #[command(flatten)]
            post_deploy_args: Option<PostDeployArgs>,
            /// Schedule the invocation at a specific time (ISO 8601 / RFC 3339 format, e.g. 2026-03-15T10:30:00Z)
            #[clap(long, requires = "trigger")]
            schedule_at: Option<Timestamp>,
            /// Fail, and run nothing, unless the agent is the incarnation with this fingerprint
            #[clap(long)]
            expected_fingerprint: Option<Uuid>,
        },
        /// Get agent metadata
        #[command(after_help = crate::command_examples::AGENT_GET)]
        Get {
            #[command(flatten)]
            agent_id: AgentIdArgs,
        },
        /// DESTRUCTIVE: Permanently deletes the agent and all of its state, including its oplog. This action is irreversible. Use `-Y/--yes` to skip the interactive confirmation.
        #[command(after_help = crate::command_examples::AGENT_DELETE)]
        Delete {
            #[command(flatten)]
            agent_id: AgentIdArgs,
        },
        /// List agents
        #[command(after_help = crate::command_examples::AGENT_LIST)]
        List {
            /// Optional filter for a specific agent type. Mutually exclusive with `--component-name`.
            #[arg(conflicts_with = "component_name")]
            agent_type_name: Option<AgentTypeName>,

            /// Optional filter for a specific component. Mutually exclusive with `<AGENT_TYPE_NAME>`.
            #[arg(long, conflicts_with = "agent_type_name")]
            component_name: Option<ComponentName>,

            /// Filter for agent metadata in form of `property op value`, combined with
            /// `and`, `or`, `not` and parentheses.
            ///
            /// Supported properties: `key`, `id`, `revision`, `status`, `mode`, `created_at`,
            /// `env.<KEY>`, `config.<PATH>`. `key` compares the canonical key text
            /// `Type(parameters)` of a keyed agent; an agent without a key never matches it.
            /// `id` compares the agent ID, a UUID.
            /// Supported operators: `==`/`=`, `!=`, `>=`, `>`, `<=`, `<`
            /// (string properties additionally support `like`, `notlike`, `startswith`).
            /// Spaces around the operator are required. `not` binds tightest, then `and`,
            /// then `or`; keywords are case-insensitive.
            /// Quote a value with `"` when it contains whitespace outside parentheses, starts
            /// with `(` or `"`, or has unbalanced parentheses or quotes; inside quotes use `\"`
            /// and `\\`. Keys such as `Counter("a b", 2)` need no extra quotes.
            ///
            /// Filter examples: `key == CounterAgent("c1")`, `revision >= 0`,
            /// `status == Running`, `env.var1 == value`, `key like worker`,
            /// `id == 00000007-0000-8000-8000-000000000001`,
            /// `(status == Failed or status == Retrying) and not env.MODE == test`.
            /// Can be used multiple times (AND condition is applied between them).
            #[arg(long)]
            filter: Vec<String>,
            /// Which agent modes to list. Ignored if a `mode ...` filter is provided
            /// explicitly via `--filter`.
            #[arg(long, default_value_t = AgentListMode::Durable)]
            mode: AgentListMode,
            /// Cursor position, if not provided, starts from the beginning.
            ///
            /// Cursor can be used to get the next page of results, use the cursor returned
            /// in the previous response.
            /// The cursor is an opaque string and must be passed back unchanged.
            ///
            /// One cursor covers every listed agent type: pass it back with the same agent
            /// type or component selection to get the next page of each type that still has
            /// more results. In `--format json/yaml/toon` the response has a `cursor` field,
            /// which is null when every listed agent type has been fully listed.
            ///
            /// With `--page`, pass back the `cursor` of the previous page instead, with the
            /// same component selection and filters.
            ///
            /// Mutually exclusive with `--refresh`.
            #[arg(long, short, value_parser = parse_cursor)]
            scan_cursor: Option<AgentListCursor>,
            /// The maximum number of returned agents; returns all values if not specified.
            /// When multiple agent types are listed, the limit is applied to each separately.
            /// With `--page`, the limit is the size of the page.
            #[arg(long, short)]
            max_count: Option<u64>,
            /// Read one page of agents: at most `--max-count` agents (default: the HTTP batch
            /// size, 50), from the selected components in the order of their names. The output
            /// has the `cursor` of the next page when there can be more agents; pass it back as
            /// `--scan-cursor`. One page
            /// shares one scan budget of the server across its agent types: it makes at most the
            /// server's configured number of page calls, each with a share of the keys of the
            /// budget, within the server's scan time. So a page with a cursor can have fewer
            /// agents, or none; follow the cursor. A page call is not retried: a page that failed
            /// can be read again with the same cursor.
            ///
            /// Mutually exclusive with `--refresh`.
            #[arg(long, conflicts_with = "refresh")]
            page: bool,
            /// When set to true it queries for most up-to-date status for each agent, default is false
            #[arg(long, default_value_t = false)]
            precise: bool,
            /// Watch mode: periodically clear the screen and redisplay the agent list.
            /// Pass without a value to use the default interval (400ms), or
            /// `--refresh=MILLIS` to set a custom polling interval.
            ///
            /// Press Ctrl+C to exit watch mode.
            ///
            /// Watch mode redraws into the alternate terminal screen, so it is
            /// intended for interactive text output only.
            ///
            /// Mutually exclusive with `--scan-cursor`.
            #[arg(long, default_missing_value = "400", value_name = "MILLIS", num_args = 0..=1, conflicts_with = "scan_cursor")]
            refresh: Option<u64>,
        },
        /// Connect to an agent and live stream its standard output, error and log channels.
        /// Structured formats emit one output document per stream event.
        #[command(after_help = crate::command_examples::AGENT_STREAM)]
        Stream {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            #[command(flatten)]
            stream_args: StreamArgs,
        },
        /// Read the agent's recorded output: its stdout, stderr and log channels as its oplog
        /// recorded them, from the retained start of the oplog. The read never loads the agent,
        /// so it also reads an unloaded or failed agent. Use `actor stream` to follow the live
        /// output. Each entry names the invocation that wrote it: background work that an
        /// invocation left running names that invocation, also when it writes after that
        /// invocation ended and `actor stream` showed the write with another invocation or with
        /// none. Structured
        /// formats emit one `agent.log` document per recorded write or log record; with
        /// `--page`, one `agent.log-page` document with one page of entries and the cursor of the
        /// next page. An entry larger than an oplog page holds is shown as omitted, with its
        /// oplog index; `actor oplog --from <index>` reads it.
        #[command(after_help = crate::command_examples::AGENT_LOG)]
        Log {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Read one page of the recorded output and print it as one `agent.log-page`
            /// document, with the `cursor` of the next page when the oplog has entries after the
            /// page. A page ends early when the server's scan budget ends the read, so a page with
            /// a cursor can have fewer entries, or none.
            #[arg(long)]
            page: bool,
            /// The `cursor` of the previous page: reads the page after it. Pass it back unchanged.
            /// A cursor of another read, such as `actor oplog`, or one past the end of the oplog,
            /// is refused as stale (`STALE_CURSOR`). A cursor below the retained start of the
            /// oplog is expired (`OPLOG_EXPIRED`).
            #[arg(long, requires = "page")]
            cursor: Option<OplogCursor>,
        },
        /// Like stream, but for helping Bridge SDK-based REPLs. Shows the output of the
        /// invocation whose accepted ID, `<AGENT_ID>.<INVOCATION_ID>`, arrives as the first line
        /// of stdin, then exits.
        #[clap(hide = true)]
        ReplStream {
            /// Agent type name
            agent_type_name: AgentTypeName,
            #[command(flatten)]
            stream_args: StreamArgs,
        },
        /// Updates an agent
        #[command(after_help = crate::command_examples::AGENT_UPDATE)]
        Update {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Update mode - auto or manual (default is auto)
            mode: Option<AgentUpdateMode>,
            /// The new revision of the updated agent (default is the current deployed revision)
            target_revision: Option<ComponentRevision>,
            /// Await the update to be completed
            #[arg(long, default_value_t = false)]
            r#await: bool,
            /// Do not wake up suspended agents, the update will be applied next time the agent wakes up
            #[arg(long, default_value_t = false)]
            disable_wakeup: bool,
        },
        /// Resume a suspended, interrupted or retrying agent
        #[command(after_help = crate::command_examples::AGENT_RESUME)]
        Resume {
            #[command(flatten)]
            agent_id: AgentIdArgs,
        },
        /// Simulates a crash on an agent for testing purposes.
        ///
        /// A durable agent recovers from its oplog and continues its running invocation. An
        /// ephemeral agent cannot recover, so the invocation that it runs fails. Use `-Y/--yes` to
        /// skip the interactive confirmation.
        #[command(after_help = crate::command_examples::AGENT_SIMULATE_CRASH)]
        SimulateCrash {
            #[command(flatten)]
            agent_id: AgentIdArgs,
        },
        /// Queries and streams an agent's oplog. An obfuscated export first requests a page at
        /// index 1. If the retained start is later, the request expires before `--from` is used.
        /// The export's data pages honor `--from`.
        /// Structured formats emit one output document per oplog entry; with `--page`, one
        /// `agent.oplog-page` document with one page of entries and the cursor of the next page.
        /// With `--obfuscate`, structured formats emit one header document, one document per entry and one coverage document.
        #[command(after_help = crate::command_examples::AGENT_OPLOG)]
        #[command(group(
            clap::ArgGroup::new("export")
                .args(["obfuscate", "follow_rpc"])
                .multiple(true)
        ))]
        Oplog {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Index of the first oplog entry to get. If missing, the oplog is returned from its retained start, the first entry that the oplog keeps. An index below the retained start is expired. Mutually exclusive with --query and --cursor.
            #[arg(long, conflicts_with_all = ["query", "cursor"])]
            from: Option<u64>,
            #[arg(
                long,
                conflicts_with = "from",
                help = crate::command_glossary::OPLOG_QUERY_SHORT,
                long_help = crate::command_glossary::OPLOG_QUERY_LONG,
                verbatim_doc_comment,
            )]
            query: Option<String>,
            /// Show the entries that oplog pages omit only by their type, timestamp and size.
            /// Oplog pages omit an entry whose encoded form is larger than a server limit (1 MiB by
            /// default), for example an entry with a large snapshot, invocation input or host call
            /// response. By default the CLI reads each omitted entry in full.
            #[arg(long, conflicts_with_all = ["obfuscate", "follow_rpc"])]
            omit_payloads: bool,
            /// Show the verified claims of the users among the callers of each invocation. The
            /// server shows them only to a reader who may read the oplog. An obfuscated export
            /// never shows claims.
            #[arg(long, conflicts_with_all = ["obfuscate", "follow_rpc"])]
            show_claims: bool,
            /// Read one page of at most the HTTP batch size (50) entries and print it as one
            /// `agent.oplog-page` document, with the `cursor` of the next page when the oplog has
            /// entries after the page. A search page ends early when the server's scan budget ends
            /// the search, so a page with a cursor can have fewer entries, or none.
            #[arg(long, conflicts_with_all = ["html", "serve", "obfuscate", "follow_rpc"])]
            page: bool,
            /// The `cursor` of the previous page: reads the page after it. Pass it back unchanged,
            /// with the same `--query`. The cursor is opaque; use `--from` to start at an oplog
            /// index. A cursor of another query or of another incarnation of the agent, or one
            /// past the end of the oplog, is refused as stale (`STALE_CURSOR`). A cursor below the retained start of the oplog is expired
            /// (`OPLOG_EXPIRED`).
            #[arg(long, requires = "page")]
            cursor: Option<OplogCursor>,
            #[command(flatten)]
            viewer: OplogViewerArgs,
            #[command(flatten)]
            export: OplogExportArgs,
        },
        /// Shows one page of the agent's timeline: its invocations, waits, outgoing calls,
        /// controls with the principal that asked for each, and errors, in oplog order, each with
        /// its timestamp and its invocation. The page has the `cursor` of the next page when the
        /// oplog has entries after it. A page ends early when the server's scan budget ends the
        /// search, so a page with a cursor can have fewer entries, or none. A page is also
        /// `incomplete` when its scan budget ends before it finds the invocation of each entry;
        /// its cursor then continues from the first entry that it did not show.
        #[command(after_help = crate::command_examples::AGENT_TIMELINE)]
        Timeline {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// The `cursor` of the previous page: reads the page after it. Pass it back
            /// unchanged. A cursor of an earlier incarnation of the agent, which was deleted and
            /// created again since, fails as not found. A cursor past the end of the oplog is
            /// refused as stale (`STALE_CURSOR`), and one below the retained start of the oplog
            /// is expired (`OPLOG_EXPIRED`).
            #[arg(long)]
            cursor: Option<crate::timeline::TimelineCursor>,
        },
        /// Shows one page of the diff of two agents: their oplogs aligned item by item from the
        /// start, the length of their common part, and the items from the first position at
        /// which they part, as pairs. Positions count items. Aligned by call (the default), an
        /// item is a host call, from its `Start` to its `End`, or one other oplog entry. Aligned
        /// by entry, each oplog entry is an item. Two items are the same when their kind, host
        /// function, request and result are the same; their indexes, timestamps and IDs do not
        /// count. A page reads one oplog page of each agent, and, aligned by call, at most one
        /// more to find the end of an open call, and up to 32 single entries again for the
        /// request body of an open HTTP `send`, each after one more read by its index when the
        /// page has no cursor there, so a page with a cursor can have no pairs while
        /// the common part goes on or a call stays open. The first page also reads the `Create`
        /// entry of each agent. A page reads the start of an item by its index when it has no
        /// cursor there, and the server scans the oplog for its component revision within one
        /// scan budget for each operand on each page. When the budget ends first, the page is
        /// `incomplete`, and its cursor continues the scan.
        #[command(after_help = crate::command_examples::AGENT_DIFF)]
        Diff {
            #[arg(help = crate::command_glossary::AGENT_ID_SHORT)]
            a: RawAgentId,
            #[arg(help = crate::command_glossary::AGENT_ID_SHORT)]
            b: RawAgentId,
            #[arg(long, value_enum, default_value_t, help = crate::command_glossary::DIFF_ALIGN)]
            align: DiffAlignment,
            /// The `cursor` of the previous page: reads the page after it. Pass it back
            /// unchanged, with the same agents and the same `--align`. A cursor holds the
            /// incarnation of each agent that the first page read, so it fails as not found
            /// (`AGENT_NOT_FOUND`) after either agent was deleted and created again.
            #[arg(long, value_parser = crate::oplog_diff::DiffCursorParser)]
            cursor: Option<Box<DiffCursor>>,
        },
        /// DESTRUCTIVE: Rewrites the agent's oplog by undoing recent operations. Reverted entries are lost. This action is irreversible. Use `-Y/--yes` to skip the interactive confirmation.
        #[command(after_help = crate::command_examples::AGENT_REVERT)]
        Revert {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Revert by oplog index. Exactly one of `--last-oplog-index` or
            /// `--number-of-invocations` must be supplied. Mutually exclusive with
            /// `--number-of-invocations`.
            #[arg(
                long,
                conflicts_with = "number_of_invocations",
                required_unless_present = "number_of_invocations"
            )]
            last_oplog_index: Option<u64>,
            /// Revert by number of invocations. Exactly one of `--last-oplog-index` or
            /// `--number-of-invocations` must be supplied. Mutually exclusive with
            /// `--last-oplog-index`.
            #[arg(
                long,
                conflicts_with = "last_oplog_index",
                required_unless_present = "last_oplog_index"
            )]
            number_of_invocations: Option<u64>,
        },
        /// List files in an agent's directory.
        ///
        /// The path is resolved inside the agent's guest filesystem (the
        /// sandboxed filesystem visible to the agent's WASM component), NOT
        /// the host filesystem of the machine running the CLI.
        ///
        /// Each listed name is in its escaped form: `\\` for a backslash, `\*`
        /// for an asterisk, `\n` and `\t`, and `\xNN` for each byte of another
        /// control character or of a name that is not UTF-8.
        #[command(after_help = crate::command_examples::AGENT_FILES)]
        Files {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Absolute path inside the agent's guest filesystem (e.g. `/`,
            /// `/data`), in the escaped form of a listing. Always starts with `/`.
            #[arg(default_value = "/")]
            path: String,
            /// List the live directory: load an unloaded agent that can run instead of listing
            /// its newest filesystem snapshot. A failed, exited or never-live agent still lists
            /// the directory of its newest snapshot, or gives AGENT_FILES_NOT_RECONSTRUCTIBLE
            /// without one.
            #[arg(long)]
            latest: bool,
        },
        /// Get contents of a file in an agent.
        ///
        /// The path is resolved inside the agent's guest filesystem (the
        /// sandboxed filesystem visible to the agent's WASM component), NOT
        /// the host filesystem of the machine running the CLI. Use `--output`
        /// to write the bytes to a host file.
        #[command(after_help = crate::command_examples::AGENT_FILE_CONTENTS)]
        FileContents {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Absolute path inside the agent's guest filesystem (e.g.
            /// `/data/state.json`), in the escaped form of a listing, such as
            /// `/logs/a\*b.log` for the file `a*b.log`. Always starts with `/`.
            path: String,
            /// Local (host) path (including filename) to save the file contents
            /// to. Use `-` to write the raw bytes to stdout. If omitted, the file
            /// is saved in the current directory under the escaped text after the
            /// last `/` of PATH, on every OS: `/logs/a\*b.log` saves as
            /// `a\*b.log`. On Windows a backslash separates paths, so a name with
            /// one fails and needs `--output`. If PATH has no file name, the file
            /// is saved as output.bin.
            #[arg(long)]
            output: Option<String>,
            /// Read the live file: load an unloaded agent that can run instead of reading its
            /// newest filesystem snapshot. A failed, exited or never-live agent still gives the
            /// file of its newest snapshot, or AGENT_FILES_NOT_RECONSTRUCTIBLE without one.
            #[arg(long)]
            latest: bool,
        },
        /// Activate an oplog processor installation for a specific agent instance.
        ///
        /// The processor must be one of the processor installations of the agent's type in its
        /// current component revision. Delivery starts again at the activation: the processor
        /// receives the entries that the agent records from now on. It does not receive the
        /// entries that the agent recorded while the installation was deactivated, unless a batch
        /// was still outstanding at the deactivation and the installation is activated before the
        /// processor confirms it: delivery then continues after that batch and includes those
        /// entries. Use `golem component get` to list the installations.
        #[command(after_help = crate::command_examples::AGENT_ACTIVATE_PROCESSOR)]
        ActivateProcessor {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Installation name of the processor to activate
            #[arg(long)]
            processor_name: String,
        },
        /// Deactivate an oplog processor installation for a specific agent instance.
        ///
        /// The processor must be one of the processor installations of the agent's type in its
        /// current component revision. The processor stops receiving this agent's entries; the
        /// entries that the agent records until the next activation are not delivered to it,
        /// except when a batch is still outstanding at the deactivation and the installation is
        /// activated before the processor confirms it. Other agents of the type keep their
        /// delivery. Use `golem component get` to list the
        /// installations.
        #[command(after_help = crate::command_examples::AGENT_DEACTIVATE_PROCESSOR)]
        DeactivateProcessor {
            #[command(flatten)]
            agent_id: AgentIdArgs,
            /// Installation name of the processor to deactivate
            #[arg(long)]
            processor_name: String,
        },
    }
}

pub mod mcp {
    use clap::Subcommand;

    #[derive(Debug, Subcommand)]
    pub enum McpSubcommand {
        /// Serve the management commands as MCP tools over stdio, for coding agents.
        ///
        /// This is the management server: one tool for each `golem actor` command and each
        /// other management command that does not need a terminal, such as `golem actor list`
        /// and `golem actor oplog`. A tool takes the command's arguments, runs the command as the
        /// CLI does, with the CLI's signed-in identity, and returns the command's JSON output.
        /// It is not the application MCP server that a deployment serves for its agents' tools.
        ///
        /// The server works in one environment, the one this command selects, for example with
        /// `golem -E app/prod mcp serve` or from the application manifest. No tool takes an
        /// environment, and a tool refuses an agent or component of another environment. Start
        /// one server for each environment.
        ///
        /// One tool has no command: `agent_oplog_export` returns one complete obfuscated
        /// report of the oplog entries from `from` to `to`, inclusive. It reads the range
        /// within one scan budget of the server, and fails with `scan-budget-exceeded` or
        /// `output-too-large` instead of returning a part of the report.
        ///
        /// The tool of a destructive command takes `confirm`, which confirms that one call as
        /// `--yes` does on the CLI. Neither `--yes` nor `cli.autoConfirm` confirms a tool call.
        /// stdin and stdout carry JSON-RPC; logs and progress go to stderr, and the server never
        /// asks a question.
        #[command(after_help = crate::command_examples::MCP_SERVE)]
        Serve,
    }
}

pub mod agent_type {
    use clap::Subcommand;
    use golem_common::model::agent::AgentTypeName;

    #[derive(Debug, Subcommand)]
    pub enum AgentTypeSubcommand {
        /// List all deployed agent types
        #[command(after_help = crate::command_examples::AGENT_TYPE_LIST)]
        List,
        /// Get deployed agent type metadata
        #[command(after_help = crate::command_examples::AGENT_TYPE_GET)]
        Get {
            /// Agent type name
            agent_type_name: AgentTypeName,
        },
    }
}

pub mod api {
    use crate::command::api::deployment::ApiDeploymentSubcommand;
    use crate::command::api::domain::ApiDomainSubcommand;
    use crate::command::api::security_scheme::ApiSecuritySchemeSubcommand;
    use clap::Subcommand;
    use std::fmt::{Debug, Formatter};
    use std::str::FromStr;

    #[derive(Clone)]
    pub struct OAuthCallbackUrl(url::Url);

    impl OAuthCallbackUrl {
        pub fn into_inner(self) -> url::Url {
            self.0
        }
    }

    impl Debug for OAuthCallbackUrl {
        fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("OAuthCallbackUrl([REDACTED])")
        }
    }

    impl FromStr for OAuthCallbackUrl {
        type Err = url::ParseError;

        fn from_str(value: &str) -> Result<Self, Self::Err> {
            value.parse().map(Self)
        }
    }

    #[derive(Debug, Subcommand)]
    pub enum ApiSubcommand {
        /// Manage API deployments
        Deployment {
            #[clap(subcommand)]
            subcommand: ApiDeploymentSubcommand,
        },
        /// Manage API Security Schemes
        SecurityScheme {
            #[clap(subcommand)]
            subcommand: ApiSecuritySchemeSubcommand,
        },
        /// Inspect, refresh and authorize MCP imports
        #[command(after_help = crate::command_examples::MCP_IMPORT)]
        McpImport {
            #[clap(subcommand)]
            subcommand: McpImportSubcommand,
        },
        /// Manage API Domains
        Domain {
            #[clap(subcommand)]
            subcommand: ApiDomainSubcommand,
        },
    }

    #[derive(Debug, Subcommand)]
    pub enum McpImportSubcommand {
        /// Inspect an import's projected tool definitions
        #[command(after_help = crate::command_examples::MCP_IMPORT)]
        Tools {
            /// Import name or unique full URL from the selected environment's manifest
            #[arg(value_name = "NAME_OR_URL")]
            import: String,
            /// Deployment revision to target; defaults to the current deployment
            #[arg(long)]
            revision: Option<golem_common::model::deployment::DeploymentRevision>,
        },
        /// Fetch fresh upstream definitions for an import
        #[command(after_help = crate::command_examples::MCP_IMPORT)]
        Refresh {
            /// Import name or unique full URL from the selected environment's manifest
            #[arg(value_name = "NAME_OR_URL")]
            import: String,
            /// Deployment revision to target; defaults to the current deployment
            #[arg(long)]
            revision: Option<golem_common::model::deployment::DeploymentRevision>,
        },
        /// Start authorization and print the provider consent URL
        #[command(after_help = crate::command_examples::MCP_IMPORT)]
        Authorize {
            /// Import name or unique full URL from the selected environment's manifest
            #[arg(value_name = "NAME_OR_URL")]
            import: String,
            /// Deployment revision; defaults to current. Mutually exclusive with --manifest
            #[arg(long)]
            revision: Option<golem_common::model::deployment::DeploymentRevision>,
            /// Use the selected environment's manifest import before deployment
            #[arg(long, conflicts_with = "revision")]
            manifest: bool,
        },
        /// Complete authorization from the exact provider callback URL
        #[command(after_help = crate::command_examples::MCP_IMPORT)]
        Complete {
            /// Import name or unique full URL from the selected environment's manifest
            #[arg(value_name = "NAME_OR_URL")]
            import: String,
            /// Exact provider callback URL received after consent, including query parameters
            callback_url: OAuthCallbackUrl,
            /// Deployment revision; defaults to current. Mutually exclusive with --manifest
            #[arg(long)]
            revision: Option<golem_common::model::deployment::DeploymentRevision>,
            /// Use the selected environment's manifest import before deployment
            #[arg(long, conflicts_with = "revision")]
            manifest: bool,
        },
        /// Show non-secret authorization state
        #[command(after_help = crate::command_examples::MCP_IMPORT)]
        Status {
            /// Import name or unique full URL from the selected environment's manifest
            #[arg(value_name = "NAME_OR_URL")]
            import: String,
            /// Deployment revision; defaults to current. Mutually exclusive with --manifest
            #[arg(long)]
            revision: Option<golem_common::model::deployment::DeploymentRevision>,
            /// Use the selected environment's manifest import before deployment
            #[arg(long, conflicts_with = "revision")]
            manifest: bool,
        },
        /// Revoke the stored grant
        #[command(after_help = crate::command_examples::MCP_IMPORT)]
        Disconnect {
            /// Import name or unique full URL from the selected environment's manifest
            #[arg(value_name = "NAME_OR_URL")]
            import: String,
            /// Deployment revision; defaults to current. Mutually exclusive with --manifest
            #[arg(long)]
            revision: Option<golem_common::model::deployment::DeploymentRevision>,
            /// Use the selected environment's manifest import before deployment
            #[arg(long, conflicts_with = "revision")]
            manifest: bool,
        },
    }

    pub mod deployment {
        use clap::Subcommand;

        #[derive(Debug, Subcommand)]
        pub enum ApiDeploymentSubcommand {
            /// Get API deployment
            #[command(after_help = crate::command_examples::API_DEPLOYMENT_GET)]
            Get {
                /// Deployment domain
                domain: String,
            },
            /// List API deployment for API definition
            #[command(after_help = crate::command_examples::API_DEPLOYMENT_LIST)]
            List,
        }
    }

    pub mod secret {
        use crate::args::{parse_secret_destination, parse_secret_path};
        use clap::{Args, Subcommand};
        use golem_common::model::agent_secret::{
            AgentSecretId, AgentSecretPath, OAuthDefinition, SecretSelector,
        };

        /// Makes the secret OAuth-backed: an operator's consent and later refreshes set its value.
        #[derive(Debug, Args)]
        pub struct SecretOAuthArgs {
            /// Make the secret OAuth-backed, with this authorization server (an HTTPS issuer URL).
            /// Its value is an access token that Golem obtains by consent and refreshes, so no
            /// value option applies.
            #[arg(long, value_name = "URL", requires_all = ["oauth_client_id", "oauth_resource"], conflicts_with_all = ["value", "value_stdin", "no_value", "replace_on_type_change"])]
            oauth_authorization_server: Option<String>,
            /// Client ID that is registered with the authorization server
            #[arg(long, value_name = "ID", requires = "oauth_authorization_server")]
            oauth_client_id: Option<String>,
            /// Path of the secret in the same environment that holds the OAuth client secret.
            /// Its destinations must include the authorization server's token endpoint.
            #[arg(long, value_name = "PATH", requires = "oauth_authorization_server")]
            oauth_client_secret: Option<String>,
            /// Scope to request. Repeat to request multiple scopes.
            #[arg(
                long = "oauth-scope",
                value_name = "SCOPE",
                requires = "oauth_authorization_server"
            )]
            oauth_scopes: Vec<String>,
            /// HTTPS URL of the resource that the access token is for
            #[arg(long, value_name = "URL", requires = "oauth_authorization_server")]
            oauth_resource: Option<String>,
        }

        impl SecretOAuthArgs {
            pub fn into_definition(self) -> Option<OAuthDefinition> {
                Some(OAuthDefinition {
                    authorization_server: self.oauth_authorization_server?,
                    client_id: self.oauth_client_id?,
                    client_secret: self.oauth_client_secret.map(|path| SecretSelector { path }),
                    scopes: self.oauth_scopes,
                    resource: self.oauth_resource?,
                })
            }
        }

        #[derive(Debug, Subcommand)]
        pub enum SecretSubcommand {
            /// Create Secret in the environment
            #[command(after_help = crate::command_examples::SECRET_CREATE)]
            Create {
                /// Path of the secret (dot-separated, e.g. "apiKey" or "db.password").
                ///
                /// Each segment is case-sensitive, so `db.password` and `Db.Password`
                /// identify different secrets.
                #[arg(value_parser = parse_secret_path)]
                path: AgentSecretPath,
                /// Type of the secret, in the source language of the current
                /// application (auto-detected). Examples:
                ///   - Rust:       `String`, `i64`, `bool`
                ///   - TypeScript: `string`, `number`, `boolean`
                ///   - Scala:      `String`, `Long`, `Boolean`
                ///   - MoonBit:    `String`, `Int`, `Bool`
                ///
                /// If parsing in the detected language fails, the other supported
                /// languages are tried as a fallback. There is no separate JSON
                /// schema for this field; it is always a type expression in one of
                /// the supported source languages.
                ///
                /// Not needed for an OAuth-backed secret, which is always a string.
                #[arg(long = "type", required_unless_present = "oauth_authorization_server")]
                secret_type: Option<String>,
                /// Value of the secret. Must match `--type` and is parsed using the
                /// project's source language syntax (e.g. `"my-key"` for strings,
                /// `42` for integers, `true` for booleans). When no value option is
                /// given, the value is prompted for with hidden input.
                #[arg(long, conflicts_with_all = ["value_stdin", "no_value"])]
                value: Option<String>,
                /// Read the value of the secret from STDIN (one trailing newline is removed)
                #[arg(long, conflicts_with_all = ["value", "no_value"])]
                value_stdin: bool,
                /// Create the secret without a value
                #[arg(long, conflicts_with_all = ["value", "value_stdin"])]
                no_value: bool,
                #[command(flatten)]
                oauth: SecretOAuthArgs,
                /// Allowed destination for the secret. Repeat to supply multiple destinations.
                /// With `--update-existing`, replaces destinations when supplied; otherwise keeps them.
                /// New secrets default to no destinations.
                #[arg(long = "destination", value_parser = parse_secret_destination)]
                destinations: Vec<String>,
                /// If a secret already exists at the path, update its value instead of failing.
                /// Fails if the existing secret has a different type, unless
                /// `--replace-on-type-change` is also given.
                /// For an OAuth-backed secret, replaces its definition. A different definition ends
                /// the current grant, and the secret then needs a new consent.
                #[arg(long)]
                update_existing: bool,
                /// With `--update-existing`: if the existing secret has a different type, delete it
                /// and create it again with the new type and value (asks for confirmation, use
                /// `-Y/--yes` to skip). The replacement is not atomic and changes the secret ID.
                #[arg(long, requires = "update_existing")]
                replace_on_type_change: bool,
            },

            /// Get Secret metadata by path or ID. Secret values are never returned.
            #[command(after_help = crate::command_examples::SECRET_GET)]
            Get {
                /// Path of the secret (dot-separated). Mutually exclusive with `--id`.
                #[arg(value_parser = parse_secret_path, required_unless_present = "id", conflicts_with = "id")]
                path: Option<AgentSecretPath>,
                /// ID of the secret (alternative to path). Mutually exclusive with the positional `<PATH>`.
                #[arg(long, required_unless_present = "path", conflicts_with = "path")]
                id: Option<AgentSecretId>,
            },

            /// Update Secret value or destinations
            #[command(after_help = crate::command_examples::SECRET_UPDATE)]
            Update {
                /// Path of the secret (dot-separated). Mutually exclusive with `--id`.
                #[arg(value_parser = parse_secret_path, required_unless_present = "id", conflicts_with = "id")]
                path: Option<AgentSecretPath>,
                /// ID of the secret (alternative to path). Mutually exclusive with the positional `<PATH>`.
                #[arg(long, required_unless_present = "path", conflicts_with = "path")]
                id: Option<AgentSecretId>,
                /// New value of the secret (e.g. "my-key" for strings, 42 for numbers). Uses the
                /// project's language syntax or JSON. When neither a value option nor
                /// `--destination` is given, the value is prompted for with hidden input.
                #[arg(long, conflicts_with_all = ["value_stdin", "unset"])]
                value: Option<String>,
                /// Read the new value of the secret from STDIN (one trailing newline is removed)
                #[arg(long, conflicts_with_all = ["value", "unset"])]
                value_stdin: bool,
                /// Remove the value of the secret
                #[arg(long, conflicts_with_all = ["value", "value_stdin"])]
                unset: bool,
                /// Replace the allowed destinations. Repeat to supply multiple destinations.
                /// Without a value option, keeps the current value and does not prompt.
                /// If omitted, keeps the current destinations.
                #[arg(long = "destination", value_parser = parse_secret_destination)]
                destinations: Vec<String>,
            },

            /// DESTRUCTIVE: Permanently deletes the secret. Any agent or API binding referencing it will start failing. This action is irreversible. Use `-Y/--yes` to skip the interactive confirmation.
            #[command(after_help = crate::command_examples::SECRET_DELETE)]
            Delete {
                /// Path of the secret (dot-separated). Mutually exclusive with --id.
                #[arg(value_parser = parse_secret_path, required_unless_present = "id", conflicts_with = "id")]
                path: Option<AgentSecretPath>,
                /// ID of the secret (alternative to path). Mutually exclusive with the positional <PATH>.
                #[arg(long, required_unless_present = "path", conflicts_with = "path")]
                id: Option<AgentSecretId>,
            },

            /// List Secrets
            #[command(after_help = crate::command_examples::SECRET_LIST)]
            List {
                /// Include environment ID and secret ID columns in text output
                #[arg(long)]
                ids: bool,
            },
        }
    }

    pub mod security_scheme {
        use clap::{Subcommand, ValueEnum};
        use golem_common::model::security_scheme::{ProviderKind, SecuritySchemeName};

        #[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
        #[clap(rename_all = "lower")]
        pub enum ProviderKindArg {
            Google,
            Facebook,
            Microsoft,
            Gitlab,
            Custom,
        }

        #[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
        #[clap(rename_all = "kebab-case")]
        pub enum LoginModeArg {
            Cookie,
            AuthorizationCodePkce,
        }

        impl From<ProviderKindArg> for ProviderKind {
            fn from(value: ProviderKindArg) -> Self {
                match value {
                    ProviderKindArg::Google => ProviderKind::Google,
                    ProviderKindArg::Facebook => ProviderKind::Facebook,
                    ProviderKindArg::Microsoft => ProviderKind::Microsoft,
                    ProviderKindArg::Gitlab => ProviderKind::Gitlab,
                    ProviderKindArg::Custom => ProviderKind::Custom,
                }
            }
        }

        #[derive(Debug, Subcommand)]
        pub enum ApiSecuritySchemeSubcommand {
            /// Create HTTP API Security Scheme
            #[command(after_help = crate::command_examples::API_SECURITY_SCHEME_CREATE)]
            Create {
                /// Security Scheme name
                security_scheme_name: SecuritySchemeName,
                /// Security Scheme provider
                #[arg(long, value_enum)]
                provider_type: ProviderKindArg,
                /// Custom provider display name (required when provider_type is custom)
                #[arg(long, required_if_eq("provider_type", "custom"))]
                custom_provider_name: Option<String>,
                /// Custom provider OIDC issuer URL (required when provider_type is custom)
                #[arg(long, required_if_eq("provider_type", "custom"))]
                custom_issuer_url: Option<String>,
                /// Security Scheme client ID
                #[arg(long)]
                client_id: String,
                /// Security Scheme client secret
                #[arg(long)]
                client_secret: String,
                #[arg(
                    long,
                    help = crate::command_glossary::SECURITY_SCHEME_SCOPE_SHORT,
                    long_help = crate::command_glossary::SECURITY_SCHEME_SCOPE_LONG,
                    verbatim_doc_comment,
                )]
                scope: Vec<String>,
                #[arg(long)]
                /// Security Scheme redirect URL
                redirect_url: String,
                /// If a security scheme with the same name already exists, update it with the
                /// given values instead of failing
                #[arg(long)]
                update_existing: bool,
                /// Login mode used by protected HTTP APIs
                #[arg(long, value_enum, default_value = "cookie")]
                login_mode: LoginModeArg,
                /// Exact allowed frontend redirect URI (repeatable; PKCE mode only)
                #[arg(long)]
                frontend_redirect_uri: Vec<String>,
                /// Exact allowed frontend origin (repeatable; PKCE mode only)
                #[arg(long)]
                frontend_origin: Vec<String>,
            },

            /// Get HTTP API Security Scheme
            #[command(after_help = crate::command_examples::API_SECURITY_SCHEME_GET)]
            Get {
                /// Security Scheme name
                security_scheme_name: SecuritySchemeName,
            },

            /// Update HTTP API Security Scheme
            #[command(after_help = crate::command_examples::API_SECURITY_SCHEME_UPDATE)]
            Update {
                /// Security Scheme name
                security_scheme_name: SecuritySchemeName,
                /// Security Scheme provider
                #[arg(long, value_enum)]
                provider_type: Option<ProviderKindArg>,
                /// Custom provider display name (required when provider_type is custom)
                #[arg(long, required_if_eq("provider_type", "custom"))]
                custom_provider_name: Option<String>,
                /// Custom provider OIDC issuer URL (required when provider_type is custom)
                #[arg(long, required_if_eq("provider_type", "custom"))]
                custom_issuer_url: Option<String>,
                /// Security Scheme client ID
                #[arg(long)]
                client_id: Option<String>,
                /// Security Scheme client secret
                #[arg(long)]
                client_secret: Option<String>,
                #[arg(
                    long,
                    help = "Replaces existing scopes (provider-specific). Pass --scope multiple times for multiple scopes. See --help.",
                    long_help = crate::command_glossary::SECURITY_SCHEME_SCOPE_LONG,
                    verbatim_doc_comment,
                )]
                scope: Option<Vec<String>>,
                /// Security Scheme redirect URL
                #[arg(long)]
                redirect_url: Option<String>,
                /// Replace the complete login-mode configuration
                #[arg(long, value_enum)]
                login_mode: Option<LoginModeArg>,
                /// Exact allowed frontend redirect URI (repeatable; requires --login-mode)
                #[arg(long)]
                frontend_redirect_uri: Vec<String>,
                /// Exact allowed frontend origin (repeatable; requires --login-mode)
                #[arg(long)]
                frontend_origin: Vec<String>,
            },

            /// Delete HTTP API Security Scheme
            #[command(after_help = crate::command_examples::API_SECURITY_SCHEME_DELETE)]
            Delete {
                /// Security Scheme name
                security_scheme_name: SecuritySchemeName,
            },

            /// List HTTP API Security Schemes
            #[command(after_help = crate::command_examples::API_SECURITY_SCHEME_LIST)]
            List,
        }
    }

    pub mod domain {
        use clap::Subcommand;

        #[derive(Debug, Subcommand)]
        pub enum ApiDomainSubcommand {
            /// List domains
            #[command(after_help = crate::command_examples::API_DOMAIN_LIST)]
            List,
            /// Register a new domain for use as the public host of an API
            /// deployment in the current environment.
            ///
            /// Prerequisites and behavior:
            ///   - You must already control the DNS for `<DOMAIN>` (and have the
            ///     ability to add records at the registrar / DNS provider).
            ///   - This command only registers the domain on the Golem side; it
            ///     does *not* configure DNS for you. You will typically need to
            ///     point an A/CNAME record at the Golem ingress and (if shown)
            ///     add any verification records returned by the response.
            ///   - After DNS has propagated, an `api deployment` targeting this
            ///     domain becomes reachable. Propagation can take from a few
            ///     minutes up to several hours depending on TTLs.
            ///   - The same domain can only be registered to one environment.
            #[command(after_help = crate::command_examples::API_DOMAIN_REGISTER)]
            Register {
                /// Domain name (e.g. `api.example.com`). Must be a fully
                /// qualified domain name; do not include a scheme or trailing
                /// slash.
                domain: String,
            },
            /// Delete an existing domain
            #[command(after_help = crate::command_examples::API_DOMAIN_DELETE)]
            Delete {
                /// Domain name
                domain: String,
            },
        }
    }
}

pub mod resource_definition {
    use clap::{Subcommand, ValueEnum};
    use golem_common::model::quota::{EnforcementAction, ResourceDefinitionId};
    use std::fmt::{Display, Formatter};
    use std::str::FromStr;

    #[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
    #[clap(rename_all = "kebab-case")]
    pub enum EnforcementActionArg {
        Throttle,
        Reject,
        Terminate,
    }

    impl Display for EnforcementActionArg {
        fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
            match self {
                EnforcementActionArg::Throttle => write!(f, "throttle"),
                EnforcementActionArg::Reject => write!(f, "reject"),
                EnforcementActionArg::Terminate => write!(f, "terminate"),
            }
        }
    }

    impl FromStr for EnforcementActionArg {
        type Err = String;

        fn from_str(s: &str) -> Result<Self, Self::Err> {
            match s {
                "throttle" => Ok(Self::Throttle),
                "reject" => Ok(Self::Reject),
                "terminate" => Ok(Self::Terminate),
                _ => Err(format!(
                    "Unknown enforcement actions: {s}. Expected one of \"throttle\", \"reject\", \"terminate\""
                )),
            }
        }
    }

    impl From<EnforcementActionArg> for EnforcementAction {
        fn from(value: EnforcementActionArg) -> Self {
            match value {
                EnforcementActionArg::Throttle => Self::Throttle,
                EnforcementActionArg::Terminate => Self::Terminate,
                EnforcementActionArg::Reject => Self::Reject,
            }
        }
    }

    #[derive(Debug, Subcommand)]
    pub enum ResourceDefinitionSubcommand {
        /// Create a quota resource definition in the environment
        #[command(after_help = crate::command_examples::RESOURCE_CREATE)]
        Create {
            /// Name of the resource (unique within the environment)
            name: String,
            #[arg(
                long,
                help = crate::command_glossary::RESOURCE_LIMIT_SHORT,
                long_help = crate::command_glossary::RESOURCE_LIMIT_LONG,
                verbatim_doc_comment,
            )]
            limit: String,
            /// Enforcement action when the limit is exceeded:
            ///   - throttle: block the offending request until capacity becomes
            ///     available again (back-pressure; default).
            ///   - reject: fail the offending acquire/use call immediately
            ///     with a quota-exceeded error; the agent can decide to handle it.
            ///   - terminate: as `reject`, but additionally terminates the
            ///     offending agent worker. Use only for hard limits where
            ///     continuing the worker is unsafe.
            #[arg(long, default_value_t = EnforcementActionArg::Throttle, verbatim_doc_comment)]
            enforcement_action: EnforcementActionArg,
            /// Singular unit label (e.g. "token")
            #[arg(long, default_value = "unit")]
            unit: String,
            /// Plural unit label (e.g. "tokens")
            #[arg(long, default_value = "units")]
            units: String,
            /// If a resource definition with the same name already exists, update it with the
            /// given values instead of failing
            #[arg(long)]
            update_existing: bool,
        },

        /// Update an existing quota resource definition
        #[command(after_help = crate::command_examples::RESOURCE_UPDATE)]
        Update {
            /// Name of the resource definition. Mutually exclusive with `--id`.
            #[arg(required_unless_present = "id", conflicts_with = "id")]
            name: Option<String>,
            /// ID of the resource definition (alternative to name). Mutually exclusive with the positional `<NAME>`.
            #[arg(long, required_unless_present = "name", conflicts_with = "name")]
            id: Option<ResourceDefinitionId>,
            #[arg(
                long,
                help = crate::command_glossary::RESOURCE_LIMIT_SHORT,
                long_help = crate::command_glossary::RESOURCE_LIMIT_LONG,
                verbatim_doc_comment,
            )]
            limit: Option<String>,
            /// New enforcement action (optional)
            #[arg(long)]
            enforcement_action: Option<EnforcementActionArg>,
            /// New singular unit label (optional)
            #[arg(long)]
            unit: Option<String>,
            /// New plural unit label (optional)
            #[arg(long)]
            units: Option<String>,
        },

        /// Delete a quota resource definition
        #[command(after_help = crate::command_examples::RESOURCE_DELETE)]
        Delete {
            /// Name of the resource definition. Mutually exclusive with `--id`.
            #[arg(required_unless_present = "id", conflicts_with = "id")]
            name: Option<String>,
            /// ID of the resource definition (alternative to name). Mutually exclusive with the positional `<NAME>`.
            #[arg(long, required_unless_present = "name", conflicts_with = "name")]
            id: Option<ResourceDefinitionId>,
        },

        /// Get a quota resource definition by name or ID
        #[command(after_help = crate::command_examples::RESOURCE_GET)]
        Get {
            /// Name of the resource definition. Mutually exclusive with `--id`.
            #[arg(required_unless_present = "id", conflicts_with = "id")]
            name: Option<String>,
            /// ID of the resource definition (alternative to name). Mutually exclusive with the positional `<NAME>`.
            #[arg(long, required_unless_present = "name", conflicts_with = "name")]
            id: Option<ResourceDefinitionId>,
        },

        /// List quota resource definitions in the environment
        #[command(after_help = crate::command_examples::RESOURCE_LIST)]
        List,
    }
}

pub mod config {
    use clap::Subcommand;
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::component::ComponentName;

    #[derive(Debug, Subcommand)]
    pub enum ConfigSubcommand {
        /// List static field types, resolved fills and source layers
        List {
            /// Limit inspection to one actor type, using its exact declared name
            #[arg(long = "actor-type", alias = "agent-type", value_name = "ACTOR_TYPE")]
            agent_type: Option<AgentTypeName>,
            /// Limit inspection to one component
            #[arg(long)]
            component: Option<ComponentName>,
        },
        /// Inspect an exact AgentType.field path
        Get {
            /// Exact AgentType.field path to inspect
            field: String,
            /// Limit inspection to one component
            #[arg(long)]
            component: Option<ComponentName>,
        },
    }
}

pub mod invocation {
    use crate::model::agent::RawAgentId;
    use crate::oplog_diff::{DiffAlignment, DiffCursor};
    use clap::{Args, Subcommand, ValueEnum};
    use jiff::Timestamp;

    #[derive(Debug, Subcommand)]
    pub enum InvocationSubcommand {
        /// Show an invocation, its state and its result
        ///
        /// Select the invocation by its ID, or by its agent and idempotency key. Exits with code
        /// 130 when the invocation was cancelled.
        #[command(after_help = crate::command_examples::INVOCATION_GET)]
        Get {
            #[command(flatten)]
            selector: InvocationSelector,
            /// Show verified caller claims; requires oplog read permission for the request entry
            #[arg(long)]
            show_claims: bool,
        },
        /// List the invocations of an agent, newest change first
        #[command(after_help = crate::command_examples::INVOCATION_LIST)]
        List {
            /// The actor whose invocations are listed
            #[arg(
                long = "actor",
                alias = "agent",
                value_name = "ACTOR",
                help = crate::command_glossary::AGENT_ID_SHORT,
                long_help = crate::command_glossary::AGENT_ID_LONG,
                verbatim_doc_comment,
            )]
            agent: RawAgentId,
            /// Only invocations of this method name, or of `tool:<tool>/<command path>`
            #[arg(long)]
            operation: Option<String>,
            /// Only invocations in one of these states; can be repeated
            #[arg(long, value_enum)]
            status: Vec<InvocationStateArg>,
            /// Only invocations of this kind
            #[arg(long, value_enum)]
            kind: Option<InvocationKindArg>,
            /// Only invocations whose last change is at or after this time (RFC 3339)
            #[arg(long)]
            since: Option<Timestamp>,
            /// Only invocations whose last change is at or before this time (RFC 3339)
            #[arg(long)]
            until: Option<Timestamp>,
            /// Invocations per page, at most 1000; the server default is 100
            #[arg(long)]
            page_size: Option<u32>,
            /// Continue from the cursor printed by an earlier page
            #[arg(long)]
            cursor: Option<String>,
        },
        /// Cancel an invocation
        ///
        /// Select the invocation by its ID, or by its agent and idempotency key. A pending or
        /// scheduled invocation is withdrawn at once. A started invocation gets a cancel request,
        /// which its code observes; it keeps running until its code returns. Prints the
        /// invocation's state after the cancel.
        #[command(after_help = crate::command_examples::INVOCATION_CANCEL)]
        Cancel {
            #[command(flatten)]
            selector: InvocationSelector,
            /// Wait until the invocation ends. Exits 0 when it ends cancelled or completed, and
            /// with an error when it ends failed or background-failed. An invocation of an
            /// interrupted agent ends only after the agent resumes
            #[arg(long, default_value_t = false)]
            r#await: bool,
        },
        /// Show the call tree below an invocation
        ///
        /// Follows the calls that the invocation made, and the calls that those made, through
        /// the oplogs of the agents. Each agent needs `oplog : read`; an agent without it shows
        /// as opaque. A tool that agent code calls shows as a node of the agent that hosts it.
        #[command(after_help = crate::command_examples::INVOCATION_TRACE)]
        Trace {
            /// Invocation ID, `<agent ID>.<UUID>`.
            /// It is resolved in the current environment; select another one with
            /// `--environment`.
            invocation_id: String,
            /// The largest number of nodes in the tree, at most 1000
            #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=1000))]
            max_nodes: u32,
        },
        /// Shows one page of the timeline of an agent's invocation: the entries of the agent's
        /// timeline that belong to the invocation, in oplog order. The page has the `cursor` of
        /// the next page when the oplog has entries after it; a page with a cursor can have
        /// fewer entries, or none. A page is also `incomplete` when its scan budget ends before
        /// it finds the invocation of each entry; its cursor then continues from the first entry
        /// that it did not show.
        #[command(after_help = crate::command_examples::INVOCATION_TIMELINE)]
        Timeline {
            /// Invocation ID, `<agent ID>.<UUID>`. It is resolved in the current environment;
            /// select another one with `--environment`. The timeline of a standalone tool
            /// invocation is not available yet.
            invocation_id: String,
            /// The `cursor` of the previous page: reads the page after it. Pass it back
            /// unchanged. A cursor of an earlier incarnation of the agent fails as not found.
            #[arg(long)]
            cursor: Option<crate::timeline::TimelineCursor>,
        },
        /// Shows one page of the diff of two invocations: the items of each invocation, as
        /// `invocation timeline` attributes them, aligned item by item from the first, with the
        /// length of their common part and the items from the first position at which they
        /// part, as pairs. Positions count items. Aligned by call (the default), an item is a
        /// host call, from its `Start` to its `End`, or one other oplog entry. Aligned by entry,
        /// each oplog entry is an item. Two items are the same when their kind, host function,
        /// request and result are the same. A page reads one oplog page of each invocation's
        /// agent, and, aligned by call, at most one more to find the end of an open call, and up
        /// to 32 single entries again for the request body of an open HTTP `send`, each after one
        /// more read by its index when the page has no cursor there, so a page
        /// with a cursor can have no pairs while the common part goes on or a call stays open.
        /// Until it finds the first entry of an invocation, a page also searches the oplog of its
        /// agent for the invocation ID: at most twice on the first page, and once on a later page.
        /// A page also reads, one entry at a time, each owner of a call that is not on its oplog
        /// page, up to the start of the invocation, and the start of an invocation that the
        /// search finds at the end of the oplog. The server scans the oplog for the component
        /// revision of each such entry within one scan budget for each operand on each page. When
        /// the budget ends first, the page is `incomplete`: it ends before the first item whose
        /// owner it did not find, and its cursor continues the scan. The first page also reads
        /// the `Create` entry of each agent.
        #[command(after_help = crate::command_examples::INVOCATION_DIFF)]
        Diff {
            /// The first invocation ID, `<agent ID>.<UUID>`. Both are resolved in the current
            /// environment; select another one with `--environment`. The diff of a standalone
            /// tool invocation is not available yet.
            a: String,
            /// The second invocation ID, `<agent ID>.<UUID>`.
            b: String,
            #[arg(long, value_enum, default_value_t, help = crate::command_glossary::DIFF_ALIGN)]
            align: DiffAlignment,
            /// The `cursor` of the previous page: reads the page after it. Pass it back
            /// unchanged, with the same invocations and the same `--align`; a cursor of other
            /// invocations is refused. A cursor holds the incarnation of each agent that the
            /// first page read, so it fails as not found (`AGENT_NOT_FOUND`) after either agent
            /// was deleted and created again.
            #[arg(long, value_parser = crate::oplog_diff::DiffCursorParser)]
            cursor: Option<Box<DiffCursor>>,
        },
    }

    #[derive(Debug, Args)]
    pub struct InvocationSelector {
        /// Invocation ID, `<agent ID>.<UUID>` or `tool:<tool name>.<UUID>`.
        /// It is resolved in the current environment; select another one with
        /// `--environment`. Mutually exclusive with `--actor` and `--idempotency-key`.
        #[arg(
            required_unless_present_any = ["agent", "tool"],
            conflicts_with_all = ["agent", "tool", "idempotency_key", "method", "command"]
        )]
        pub invocation_id: Option<String>,
        /// The actor that received the invocation; requires `--idempotency-key`
        #[arg(
            long = "actor",
            alias = "agent",
            value_name = "ACTOR",
            requires = "idempotency_key",
            help = crate::command_glossary::AGENT_ID_SHORT,
            long_help = crate::command_glossary::AGENT_ID_LONG,
            verbatim_doc_comment,
        )]
        pub agent: Option<RawAgentId>,
        /// The function; with `--actor`, finds invocations hosted on that actor
        #[arg(
            long = "function",
            alias = "tool",
            value_name = "FUNCTION",
            requires = "idempotency_key",
            conflicts_with = "method"
        )]
        pub tool: Option<String>,
        /// The tool command path, for example `x y`; without it, finds every matching command
        #[arg(long, requires = "tool")]
        pub command: Option<String>,
        /// The idempotency key the invocation was made with
        #[arg(long)]
        pub idempotency_key: Option<String>,
        /// The method or `tool:<tool>/<command path>`, when the same key was used for more than
        /// one operation on the agent
        #[arg(long, requires = "idempotency_key")]
        pub method: Option<String>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
    pub enum InvocationStateArg {
        Scheduled,
        Pending,
        Running,
        Waiting,
        Retrying,
        Interrupted,
        Completed,
        BackgroundFailed,
        Failed,
        Cancelled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
    pub enum InvocationKindArg {
        Method,
        Constructor,
        Tool,
    }
}

pub mod volume {
    #[derive(Debug, Clone, clap::Subcommand)]
    pub enum VolumeSubcommand {
        /// Register an S3 volume
        Create {
            /// Name of the volume in the environment's volume catalog
            name: String,
            #[clap(flatten)]
            target: VolumeTargetArgs,
        },
        /// Replace the full storage target. Omit --prefix for the bucket root and --endpoint to remove the custom endpoint.
        Update {
            /// Name of the volume in the environment's volume catalog
            name: String,
            #[clap(flatten)]
            target: VolumeTargetArgs,
        },
        /// Retire the name without deleting files or entry revisions
        Delete {
            /// Name of the volume in the environment's volume catalog
            name: String,
        },
        /// List active catalog entries
        List,
    }

    #[derive(Clone, clap::Args)]
    pub struct VolumeTargetArgs {
        /// S3 bucket name
        #[clap(long)]
        pub bucket: String,
        /// Empty for the bucket root, or a relative directory path ending in '/' (at most 1024 bytes)
        #[clap(long, default_value = "")]
        pub prefix: String,
        /// AWS signing region
        #[clap(long)]
        pub region: String,
        /// S3-compatible endpoint, if different from AWS
        #[clap(long)]
        pub endpoint: Option<String>,
        /// Exact dot-separated environment secret path, for example aws.corpus-reader
        #[clap(long, allow_hyphen_values = true)]
        pub auth: String,
    }

    impl std::fmt::Debug for VolumeTargetArgs {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("VolumeTargetArgs")
                .field("bucket", &self.bucket)
                .field("prefix", &self.prefix)
                .field("region", &self.region)
                .finish_non_exhaustive()
        }
    }
}

pub mod retry_policy {
    use clap::Subcommand;
    use golem_common::model::retry_policy::RetryPolicyId;

    #[derive(Debug, Subcommand)]
    pub enum RetryPolicySubcommand {
        /// Create a retry policy in the environment
        #[command(after_help = crate::command_examples::RETRY_POLICY_CREATE)]
        Create {
            /// Name of the retry policy
            name: String,
            /// Priority (higher = checked first)
            #[arg(long)]
            priority: u32,
            #[arg(
                long,
                help = crate::command_glossary::RETRY_PREDICATE_SHORT,
                long_help = crate::command_glossary::RETRY_PREDICATE_LONG,
                verbatim_doc_comment,
            )]
            predicate: String,
            #[arg(
                long,
                help = crate::command_glossary::RETRY_POLICY_SHORT,
                long_help = crate::command_glossary::RETRY_POLICY_LONG,
                verbatim_doc_comment,
            )]
            policy: String,
            /// If a retry policy with the same name already exists, update it with the given
            /// values instead of failing
            #[arg(long)]
            update_existing: bool,
        },

        /// List retry policies in the environment
        #[command(after_help = crate::command_examples::RETRY_POLICY_LIST)]
        List,

        /// Get a retry policy by name or ID
        #[command(after_help = crate::command_examples::RETRY_POLICY_GET)]
        Get {
            /// Name of the retry policy. Mutually exclusive with `--id`.
            #[arg(required_unless_present = "id", conflicts_with = "id")]
            name: Option<String>,
            /// ID of the retry policy (alternative to name). Mutually exclusive with the positional `<NAME>`.
            #[arg(long, required_unless_present = "name", conflicts_with = "name")]
            id: Option<RetryPolicyId>,
        },

        /// Update a retry policy
        #[command(after_help = crate::command_examples::RETRY_POLICY_UPDATE)]
        Update {
            /// Name of the retry policy. Mutually exclusive with `--id`.
            #[arg(required_unless_present = "id", conflicts_with = "id")]
            name: Option<String>,
            /// ID of the retry policy (alternative to name). Mutually exclusive with the positional `<NAME>`.
            #[arg(long, required_unless_present = "name", conflicts_with = "name")]
            id: Option<RetryPolicyId>,
            /// New priority (optional)
            #[arg(long)]
            priority: Option<u32>,
            #[arg(
                long,
                help = crate::command_glossary::RETRY_PREDICATE_SHORT,
                long_help = crate::command_glossary::RETRY_PREDICATE_LONG,
                verbatim_doc_comment,
            )]
            predicate: Option<String>,
            #[arg(
                long,
                help = crate::command_glossary::RETRY_POLICY_SHORT,
                long_help = crate::command_glossary::RETRY_POLICY_LONG,
                verbatim_doc_comment,
            )]
            policy: Option<String>,
        },

        /// Delete a retry policy
        #[command(after_help = crate::command_examples::RETRY_POLICY_DELETE)]
        Delete {
            /// Name of the retry policy. Mutually exclusive with `--id`.
            #[arg(required_unless_present = "id", conflicts_with = "id")]
            name: Option<String>,
            /// ID of the retry policy (alternative to name). Mutually exclusive with the positional `<NAME>`.
            #[arg(long, required_unless_present = "name", conflicts_with = "name")]
            id: Option<RetryPolicyId>,
        },
    }
}

pub mod plugin {
    use crate::command::shared_args::AccountScopeOptionalArgs;
    use crate::model::input::PathBufOrStdin;
    use clap::Subcommand;
    use uuid::Uuid;

    #[derive(Debug, Subcommand)]
    pub enum PluginSubcommand {
        /// List account plugins
        #[command(after_help = crate::command_examples::PLUGIN_LIST)]
        List {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
        },
        /// Get plugin details
        #[command(after_help = crate::command_examples::PLUGIN_GET)]
        Get {
            /// Plugin name. Must be used together with VERSION.
            #[arg(
                value_name = "NAME",
                required_unless_present = "id",
                conflicts_with = "id"
            )]
            name: Option<String>,
            /// Plugin version. Must be used together with NAME.
            #[arg(
                value_name = "VERSION",
                required_unless_present = "id",
                conflicts_with = "id"
            )]
            version: Option<String>,
            /// Plugin ID. Conflicts with NAME, VERSION, and account scope.
            #[arg(long, required_unless_present_all = ["name", "version"], conflicts_with_all = ["name", "version", "account", "account_id"])]
            id: Option<Uuid>,
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
        },
        /// Register a new plugin for the account
        #[command(after_help = crate::command_examples::PLUGIN_REGISTER)]
        Register {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
            #[arg(
                help = crate::command_glossary::PLUGIN_MANIFEST_SHORT,
                long_help = crate::command_glossary::PLUGIN_MANIFEST_LONG,
                verbatim_doc_comment,
            )]
            manifest: PathBufOrStdin,
        },
        /// Unregister a plugin
        #[command(after_help = crate::command_examples::PLUGIN_UNREGISTER)]
        Unregister {
            /// Plugin name. Must be used together with VERSION.
            #[arg(
                value_name = "NAME",
                required_unless_present = "id",
                conflicts_with = "id"
            )]
            name: Option<String>,
            /// Plugin version. Must be used together with NAME.
            #[arg(
                value_name = "VERSION",
                required_unless_present = "id",
                conflicts_with = "id"
            )]
            version: Option<String>,
            /// Plugin ID. Conflicts with NAME, VERSION, and account scope.
            #[arg(long, required_unless_present_all = ["name", "version"], conflicts_with_all = ["name", "version", "account", "account_id"])]
            id: Option<Uuid>,
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
        },
    }
}

pub mod profile {
    use crate::command::profile::config::ProfileConfigSubcommand;
    use crate::config::ProfileName;
    use crate::model::format::Format;
    use clap::{Subcommand, ValueEnum};
    use url::Url;

    #[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
    #[clap(rename_all = "kebab-case")]
    pub enum ProfileAuthMode {
        #[value(name = "oauth2")]
        OAuth2,
        Static,
    }

    #[allow(clippy::large_enum_variant)]
    #[derive(Debug, Subcommand)]
    pub enum ProfileSubcommand {
        /// Create a new global profile, call without <NAME> for interactive setup
        #[command(after_help = crate::command_examples::PROFILE_NEW)]
        New {
            /// Name of the newly created profile
            name: Option<ProfileName>,
            /// Switch to the profile after creation
            #[arg(long)]
            set_active: bool,
            /// URL of Golem Component service
            #[arg(long)]
            url: Option<Url>,
            /// URL of Golem Worker service, if not provided defaults to component-url
            #[arg(long)]
            worker_url: Option<Url>,
            /// Default output format for this profile
            #[arg(long, default_value_t = Format::Text)]
            default_format: Format,
            /// How the profile authenticates: `oauth2` (interactive browser login,
            /// the default) or `static` (a pre-issued token). Defaults to `static`
            /// when `--static-token` is given.
            #[arg(long, value_enum, verbatim_doc_comment)]
            auth: Option<ProfileAuthMode>,
            /// Static authentication token (implies `--auth static`). With
            /// `--auth static` and no token given, you are prompted for it.
            #[arg(long, verbatim_doc_comment)]
            static_token: Option<String>,
            /// Accept invalid certificates.
            ///
            /// Disables certificate validation.
            /// Warning! Any certificate will be trusted for use.
            /// This includes expired certificates.
            /// This introduces significant vulnerabilities, and should only be used as a last resort.
            #[arg(long, hide = true)]
            allow_insecure: bool,
        },
        /// List global profiles
        #[command(after_help = crate::command_examples::PROFILE_LIST)]
        List,
        /// Set the active global default profile
        #[command(after_help = crate::command_examples::PROFILE_SWITCH)]
        Switch {
            /// Profile name to switch to
            profile_name: ProfileName,
        },
        /// Show global profile details
        #[command(after_help = crate::command_examples::PROFILE_GET)]
        Get {
            /// Name of profile to show, shows active profile if not specified.
            profile_name: Option<ProfileName>,
        },
        /// Remove global profile
        #[command(after_help = crate::command_examples::PROFILE_DELETE)]
        Delete {
            /// Profile name to delete
            profile_name: ProfileName,
        },
        /// Configure global profile
        Config {
            /// Profile name
            profile_name: ProfileName,
            #[command(subcommand)]
            subcommand: ProfileConfigSubcommand,
        },
    }

    pub mod config {
        use crate::model::format::Format;
        use clap::Subcommand;

        #[derive(Debug, Subcommand)]
        pub enum ProfileConfigSubcommand {
            /// Set default output format for the requested profile
            #[command(after_help = crate::command_examples::PROFILE_CONFIG_SET_FORMAT)]
            SetFormat {
                /// CLI output format
                format: Format,
            },
        }
    }
}

pub mod api_token {
    use crate::args::parse_instant;
    use clap::Subcommand;
    use golem_common::model::auth::TokenId;
    use jiff::Timestamp;

    #[derive(Debug, Subcommand)]
    pub enum ApiTokenSubcommand {
        /// List tokens
        #[command(after_help = crate::command_examples::API_TOKEN_LIST)]
        List,
        /// Create a new token. The token secret is intentionally printed once, including in structured output; store it securely.
        #[command(after_help = crate::command_examples::API_TOKEN_NEW)]
        New {
            /// Expiration timestamp of the generated token, in RFC 3339 format
            /// with explicit UTC offset, e.g. `2026-12-31T23:59:59Z` or
            /// `2026-12-31T23:59:59+00:00`. Naive (timezone-less) datetimes and
            /// relative durations like `30d` are NOT accepted. Defaults to
            /// the year-2100 sentinel below.
            #[arg(long, value_parser = parse_instant, default_value = "2100-01-01T00:00:00Z")]
            expires_at: Timestamp,
        },
        /// Delete an existing token
        #[command(after_help = crate::command_examples::API_TOKEN_DELETE)]
        Delete {
            /// Token ID
            token_id: TokenId,
        },
    }
}

pub mod account {
    use crate::command::shared_args::AccountScopeOptionalArgs;
    use clap::{Args, Subcommand};
    use golem_common::model::account_usage::{
        AccountUsagePeriod, DEFAULT_ACCOUNT_USAGE_HISTORY_PERIODS,
    };
    use golem_common::model::permission_share::PermissionShareId;

    #[derive(Debug, Subcommand)]
    pub enum AccountUsageSubcommand {
        /// Show account usage for the current or selected UTC billing period.
        #[command(after_help = crate::command_examples::ACCOUNT_USAGE_SHOW)]
        Show {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// Billing period in YYYY-MM format.
            #[arg(long)]
            period: Option<AccountUsagePeriod>,
        },
        /// Show sparse account usage for closed UTC billing periods, newest first.
        #[command(after_help = crate::command_examples::ACCOUNT_USAGE_HISTORY)]
        History {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// Number of closed periods to show.
            #[arg(long, default_value_t = DEFAULT_ACCOUNT_USAGE_HISTORY_PERIODS)]
            last: usize,
        },
    }

    #[derive(Debug, Subcommand)]
    pub enum AccountLimitsSubcommand {
        /// Show effective storage and memory limits.
        #[command(after_help = crate::command_examples::ACCOUNT_LIMITS_SHOW)]
        Show {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
        },
        /// Set one storage or memory limit.
        #[command(after_help = crate::command_examples::ACCOUNT_LIMITS_SET)]
        Set {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// Maximum storage per actor in bytes. Cannot exceed the plan ceiling.
            #[arg(
                long = "max-storage-per-actor",
                alias = "max-storage-per-agent",
                value_name = "BYTES",
                required_unless_present = "max_memory_per_agent",
                conflicts_with = "max_memory_per_agent"
            )]
            max_storage_per_agent: Option<u64>,

            /// Maximum linear memory per actor in bytes.
            #[arg(
                long = "max-memory-per-actor",
                alias = "max-memory-per-agent",
                value_name = "BYTES"
            )]
            max_memory_per_agent: Option<u64>,
        },
        /// Clear one per-agent resource override.
        #[command(after_help = crate::command_examples::ACCOUNT_LIMITS_UNSET)]
        Unset {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// Clear the maximum storage per-actor override.
            #[arg(
                long = "max-storage-per-actor",
                alias = "max-storage-per-agent",
                required_unless_present = "max_memory_per_agent",
                conflicts_with = "max_memory_per_agent"
            )]
            max_storage_per_agent: bool,

            /// Clear the maximum memory per-actor override.
            #[arg(long = "max-memory-per-actor", alias = "max-memory-per-agent")]
            max_memory_per_agent: bool,
        },
    }

    #[derive(Debug, Args)]
    pub struct PermissionShareGrantArgs {
        /// Lower positive permission grant. Can be specified multiple times.
        #[arg(long = "lower-positive", action = clap::ArgAction::Append)]
        pub lower_positive: Option<Vec<String>>,

        /// Lower negative permission grant. Can be specified multiple times.
        #[arg(long = "lower-negative", action = clap::ArgAction::Append)]
        pub lower_negative: Option<Vec<String>>,
    }

    #[derive(Debug, Subcommand)]
    pub enum PermissionShareSubcommand {
        /// List permission shares owned by this account, or received by this account with --received.
        #[command(after_help = crate::command_examples::ACCOUNT_PERMISSION_SHARE_LIST)]
        List {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// List permission shares targeting the account instead of owned by the account.
            #[arg(long)]
            received: bool,
        },
        /// Get a permission share by ID.
        #[command(after_help = crate::command_examples::ACCOUNT_PERMISSION_SHARE_GET)]
        Get {
            /// Permission share ID.
            permission_share_id: PermissionShareId,
        },
        /// Get a permission share by owner account and name.
        #[command(after_help = crate::command_examples::ACCOUNT_PERMISSION_SHARE_GET_BY_NAME)]
        GetByName {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// Permission share name.
            name: String,
        },
        /// Create a new permission share.
        #[command(after_help = crate::command_examples::ACCOUNT_PERMISSION_SHARE_NEW)]
        New {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// Target account email receiving the permissions.
            target_account_email: String,

            /// Permission share name.
            name: String,

            #[command(flatten)]
            grants: PermissionShareGrantArgs,
        },
        /// Update an existing permission share.
        #[command(after_help = crate::command_examples::ACCOUNT_PERMISSION_SHARE_UPDATE)]
        Update {
            /// Permission share ID.
            permission_share_id: PermissionShareId,

            /// New permission share name. Defaults to the existing name.
            #[arg(long)]
            name: Option<String>,

            #[command(flatten)]
            grants: PermissionShareGrantArgs,
        },
        /// Delete an existing permission share.
        #[command(after_help = crate::command_examples::ACCOUNT_PERMISSION_SHARE_DELETE)]
        Delete {
            /// Permission share ID.
            permission_share_id: PermissionShareId,
        },
    }

    #[derive(Debug, Subcommand)]
    pub enum AccountSubcommand {
        /// Get information about the account
        #[command(after_help = crate::command_examples::ACCOUNT_GET)]
        Get {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
        },
        /// Update some information about the account.
        ///
        /// The account email is immutable after account creation.
        #[command(after_help = crate::command_examples::ACCOUNT_UPDATE)]
        Update {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
            /// New name to set for the account.
            account_name: String,
        },
        /// Add a new account
        #[command(after_help = crate::command_examples::ACCOUNT_NEW)]
        New {
            /// The new account's name
            account_name: String,
            /// The new account's email address
            account_email: String,
        },
        /// DESTRUCTIVE: Permanently deletes the account. This action is irreversible. Use `-Y/--yes` to skip the interactive confirmation.
        #[command(after_help = crate::command_examples::ACCOUNT_DELETE)]
        Delete {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,
        },
        /// Show current or historical account usage.
        Usage {
            #[command(subcommand)]
            subcommand: AccountUsageSubcommand,
        },
        /// Show or change per-agent memory and storage limits.
        Limits {
            #[command(subcommand)]
            subcommand: AccountLimitsSubcommand,
        },
        /// Manage permission shares owned by an account.
        PermissionShare {
            #[command(subcommand)]
            subcommand: PermissionShareSubcommand,
        },
    }
}

pub mod card {
    use crate::command::shared_args::AccountScopeOptionalArgs;
    use crate::model::agent::RawAgentId;
    use clap::Subcommand;
    use golem_common::model::card::CardId;

    #[derive(Debug, Subcommand)]
    pub enum CardSubcommand {
        /// List cards owned by an account, or cards in an actor's wallet with --actor.
        #[command(after_help = crate::command_examples::CARD_LIST)]
        List {
            #[command(flatten)]
            account: AccountScopeOptionalArgs,

            /// List cards in an actor's wallet instead of account-owned cards. Activates the actor if not already active.
            #[arg(long = "actor", alias = "agent", value_name = "ACTOR", conflicts_with_all = ["account", "account_id"])]
            agent: Option<RawAgentId>,

            /// Include account root cards. If no include flags are set, all account card kinds are included.
            #[arg(long, conflicts_with = "agent")]
            include_root: bool,

            /// Include permission-share cards. If no include flags are set, all account card kinds are included.
            #[arg(long, conflicts_with = "agent")]
            include_permission_shares: bool,

            /// Include environment-default cards. If no include flags are set, all account card kinds are included.
            #[arg(long, conflicts_with = "agent")]
            include_environment_defaults: bool,

            /// Include actor-initial cards. If no include flags are set, all account card kinds are included.
            #[arg(
                long = "include-actor-initials",
                alias = "include-agent-initials",
                conflicts_with = "agent"
            )]
            include_agent_initials: bool,
        },

        /// Get a card by ID.
        #[command(after_help = crate::command_examples::CARD_GET)]
        Get {
            /// Card ID.
            card_id: CardId,
        },

        /// Revoke a card and all its descendants. DESTRUCTIVE.
        #[command(after_help = crate::command_examples::CARD_REVOKE)]
        Revoke {
            /// Card ID to revoke.
            card_id: CardId,
        },
    }
}

pub mod server {
    use clap::{Args, Subcommand};
    use std::path::PathBuf;

    #[derive(Debug, Args, Default)]
    pub struct RunArgs {
        /// TOML configuration file with the common server settings. Unsupported settings go
        /// under `advanced.<service>`, with their service paths unchanged.
        /// `GOLEM__<SETTING>` and `GOLEM_ADVANCED__<SERVICE>__<PATH>` environment variables
        /// override the file within their channel. Advanced settings override supported settings,
        /// even when the advanced value comes from the file. The flags below override both.
        #[clap(long, value_name = "FILE")]
        pub config: Option<PathBuf>,

        /// Override detected system memory for agent admission and eviction (e.g. 2GiB or 500MB).
        /// Overrides advanced.worker_executor.memory.system_memory_override and
        /// localServer.systemMemoryOverride. The executor reserves 20% for host overhead. This is
        /// not a hard RSS limit.
        #[clap(long, value_parser = golem_service_support::config::byte_size::parse_positive)]
        pub system_memory_override: Option<std::num::NonZeroU64>,

        /// IP address to serve the main API on, defaults to 127.0.0.1. The server refuses an
        /// address that is not loopback while the configuration uses a well-known default secret,
        /// such as the local admin token.
        #[clap(long)]
        pub router_addr: Option<String>,

        /// Port to serve the main API on, defaults to 9881
        #[clap(long)]
        pub router_port: Option<u16>,

        /// Port to serve custom requests on, defaults to 9006
        #[clap(long)]
        pub custom_request_port: Option<u16>,

        /// Port to serve the MCP (Model Context Protocol) server on, defaults
        /// to 9007. The MCP endpoint exposes the local server's capabilities
        /// to MCP-aware clients (such as coding agents) over HTTP.
        #[clap(long)]
        pub mcp_port: Option<u16>,

        #[clap(
            long,
            help = crate::command_glossary::PORTS_FILE_SHORT,
            long_help = crate::command_glossary::PORTS_FILE_LONG,
            verbatim_doc_comment,
        )]
        pub ports_file: Option<PathBuf>,

        /// Directory to store data in. Uses localServer.dataDir from the manifest if set;
        /// otherwise defaults to:
        ///   Linux: $XDG_DATA_HOME/golem, or $HOME/.local/share/golem if unset
        ///   macOS: $HOME/Library/Application Support/golem
        ///   Windows: %LOCALAPPDATA%\golem (usually C:\Users\<user>\AppData\Local\golem)
        #[clap(long, verbatim_doc_comment)]
        pub data_dir: Option<PathBuf>,

        /// Clean the data directory immediately before starting the server,
        /// then start it. This is equivalent to running `golem-cli server clean`
        /// followed by `golem-cli server run`, but in a single step. Unlike
        /// `server clean`, this does not exit afterwards; the server keeps
        /// running with a fresh data directory. The resolved data directory is
        /// shown for confirmation before deletion. Use `-Y/--yes` to skip the
        /// interactive confirmation.
        #[clap(long)]
        pub clean: bool,

        /// Set the root of the agent filesystem directories. On macOS, the
        /// local server uses APFS and defaults to <data_dir>/agents. On other
        /// platforms, this selects Directory storage instead of Temporary.
        /// Filesystem TOML and environment settings can override this root.
        /// The directory layout is:
        ///   <root>/<environment_id>/<component_id>/<agent_segment>/
        /// The agent segment is the agent name, with each character that is not
        /// an ASCII letter, a digit, `-` or `_` replaced by `_`, cut to 32
        /// characters, then `-` and the BLAKE3 hash of the agent id.
        #[clap(long = "actor-filesystem-root", alias = "agent-filesystem-root")]
        pub agent_filesystem_root: Option<PathBuf>,
    }

    #[derive(Debug, Subcommand)]
    pub enum ServerSubcommand {
        /// Run golem server. Without `--config` it uses the local development configuration. This is a long-running process and emits human-readable log output; the global `--format` flag is ignored. Use `--ports-file` to capture the bound ports as machine-readable JSON.
        #[command(after_help = crate::command_examples::SERVER_RUN)]
        Run {
            #[clap(flatten)]
            args: RunArgs,
        },
        /// DESTRUCTIVE: Permanently deletes the local server data directory, including all components, agents and oplogs created via the local server. Uses the data directory that `server run` with the same `--config` file, `GOLEM__` environment variables and manifest would use: `data_dir`, then localServer.dataDir from the discovered manifest, then the platform default. Refuses when a store of the configuration, such as a Postgres database or S3 blob storage, keeps state outside the data directory. The resolved directory is shown for confirmation; use -Y/--yes to skip the prompt. Pass -X to ignore manifest configuration. Filesystem roots are always rejected. This action is irreversible.
        #[command(after_help = crate::command_examples::SERVER_CLEAN)]
        Clean {
            /// The `server run --config` file of the server. Its `data_dir`, overridden by the
            /// `GOLEM__DATA_DIR` environment variable, selects the directory to delete.
            #[clap(long, value_name = "FILE")]
            config: Option<PathBuf>,
        },
    }
}

pub fn builtin_exec_subcommands() -> BTreeSet<String> {
    GolemCliCommand::command()
        .find_subcommand("exec")
        .unwrap()
        .get_subcommands()
        .map(|subcommand| subcommand.get_name().to_string())
        .collect()
}

fn help_target_to_subcommand_names(target: ShowClapHelpTarget) -> Vec<&'static str> {
    match target {
        ShowClapHelpTarget::AppNew => vec!["new"],
        ShowClapHelpTarget::ProfileNew => vec!["profile", "new"],
        ShowClapHelpTarget::SecretCreate => vec!["secret", "create"],
        ShowClapHelpTarget::SecretUpdate => vec!["secret", "update"],
    }
}

pub fn help_target_to_command(target: ShowClapHelpTarget) -> Command {
    let command = GolemCliCommand::command();
    let mut command = &command;

    for subcommand in help_target_to_subcommand_names(target) {
        command = command.find_subcommand(subcommand).unwrap();
    }

    command.clone()
}

#[cfg(test)]
mod test {
    use crate::command::account::{
        AccountLimitsSubcommand, AccountSubcommand, AccountUsageSubcommand,
    };
    use crate::command::shared_args::PostDeployArgs;
    use crate::command::worker::AgentSubcommand;
    use crate::command::{
        GolemCliCommand, GolemCliSubcommand, builtin_exec_subcommands,
        help_target_to_subcommand_names, parse_agent_stream_ping_interval,
    };
    use crate::error::ShowClapHelpTarget;
    use crate::model::agent::AgentUpdateMode;
    use crate::model::format::Format;
    use clap::builder::StyledStr;
    use clap::{Command, CommandFactory, Parser};
    use itertools::Itertools;
    use std::collections::{BTreeMap, BTreeSet};
    use strum::IntoEnumIterator;
    use test_r::test;

    #[test]
    fn generate_bridge_parses_repeated_rust_configuration_options() {
        let command = GolemCliCommand::try_parse_from([
            "golem",
            "generate-bridge",
            "--language",
            "rust",
            "--derive-rule",
            "^Order=serde::Serialize",
            "--derive-rule",
            "Result$=Eq,Hash",
            "--rust-dependency",
            "serde_with = { version = \"3\", features = [\"macros\"] }",
            "--rust-dependency",
            "local = { path = \"../local\", package = \"actual\" }",
        ])
        .unwrap();
        let GolemCliSubcommand::GenerateBridge {
            derive_rule,
            rust_dependency,
            ..
        } = command.subcommand
        else {
            panic!("expected generate-bridge command");
        };
        assert_eq!(derive_rule.len(), 2);
        assert_eq!(rust_dependency.len(), 2);
    }

    #[test]
    fn secret_create_parses_an_oauth_definition() {
        use crate::command::api::secret::SecretSubcommand;

        let parse = |options: &[&str]| {
            let args = ["golem", "secret", "create", "github"];
            GolemCliCommand::try_parse_from(args.iter().chain(options))
        };
        let oauth = [
            "--oauth-authorization-server",
            "https://login.example.com",
            "--oauth-client-id",
            "client",
            "--oauth-client-secret",
            "clientSecret",
            "--oauth-scope",
            "read",
            "--oauth-scope",
            "write",
            "--oauth-resource",
            "https://api.example.com",
        ];
        let GolemCliSubcommand::Secret {
            subcommand:
                SecretSubcommand::Create {
                    secret_type,
                    oauth: definition,
                    ..
                },
        } = parse(&oauth).unwrap().subcommand
        else {
            panic!("expected secret create");
        };
        assert_eq!(secret_type, None);
        assert_eq!(
            serde_json::to_value(definition.into_definition()).unwrap(),
            serde_json::json!({
                "authorizationServer": "https://login.example.com",
                "clientId": "client",
                "clientSecret": {"$secret": "clientSecret"},
                "scopes": ["read", "write"],
                "resource": "https://api.example.com"
            })
        );

        for extra in [
            &["--value", "typed"][..],
            &["--value-stdin"],
            &["--no-value"],
            // The replacement deletes the secret before the server checks the definition.
            &["--update-existing", "--replace-on-type-change"],
        ] {
            assert!(parse(&[&oauth, extra].concat()).is_err(), "{extra:?}");
        }
        // Without the client ID, without the resource, without the server, and without a type.
        for options in [&oauth[..2], &oauth[..4], &oauth[2..], &[]] {
            assert!(parse(options).is_err(), "{options:?}");
        }
    }

    /// A cursor that is not valid is refused without its text: a cursor is long and names where
    /// the frames of a request body lie.
    #[test]
    fn a_diff_cursor_that_is_not_valid_is_refused_without_its_text() {
        let given = "NOT_A_DIFF_CURSOR_GIVEN";
        for command in ["agent", "invocation"] {
            let error = GolemCliCommand::try_parse_from([
                "golem", command, "diff", "a", "b", "--cursor", given,
            ])
            .expect_err("the cursor is not valid");
            let text = error.to_string();
            assert!(text.contains("Invalid diff cursor"), "{command}: {text}");
            assert!(!text.contains(given), "{command}: {text}");
        }
    }

    /// A valid cursor goes through `--cursor` of both diff commands with all its state.
    #[test]
    fn a_diff_cursor_that_is_valid_is_parsed_with_its_state() {
        use crate::command::invocation::InvocationSubcommand;
        use crate::oplog_diff::DiffCursor;
        use std::str::FromStr;
        let given = "entry.00000000-0000-0000-0000-0000000000f1.00000000-0000-0000-0000-0000000000f2.00000000-0000-0000-0000-00000000000a.n.5.4.f8.n.20.r.n.n.2:1,6:4.n.9-0.27=^21.n.n";
        let expected = DiffCursor::from_str(given).unwrap();

        let AgentSubcommand::Diff { cursor, .. } =
            agent_subcommand(["diff", "a", "b", "--cursor", given])
        else {
            panic!("expected agent diff");
        };
        assert_eq!(cursor.as_deref(), Some(&expected));

        let command = GolemCliCommand::try_parse_from([
            "golem",
            "invocation",
            "diff",
            "a",
            "b",
            "--cursor",
            given,
        ])
        .unwrap_or_else(|error| panic!("{error}"));
        let GolemCliSubcommand::Invocation {
            subcommand: InvocationSubcommand::Diff { cursor, .. },
        } = command.subcommand
        else {
            panic!("expected invocation diff");
        };
        assert_eq!(cursor.as_deref(), Some(&expected));
    }

    #[test]
    fn agent_stream_ping_interval_rejects_zero_duration() {
        // A syntactically valid ISO-8601 zero would panic `tokio::time::interval`; it must
        // surface as a configuration error instead of crashing streaming.
        assert!(parse_agent_stream_ping_interval("PT0S").is_err());
        assert!(parse_agent_stream_ping_interval("PT0H0M0S").is_err());

        let parsed = parse_agent_stream_ping_interval("PT2S").expect("PT2S is a valid interval");
        assert_eq!(parsed, std::time::Duration::from_secs(2));

        assert!(parse_agent_stream_ping_interval("not-a-duration").is_err());
    }

    #[test]
    fn format_flag_accepts_the_names_profile_config_accepts() {
        for (name, expected) in [
            ("pretty", Format::PrettyJson),
            ("pretty-json", Format::PrettyJson),
            ("pretty-yaml", Format::PrettyYaml),
            ("toon", Format::Toon),
        ] {
            let command = GolemCliCommand::try_parse_from(["golem", "--format", name, "build"])
                .unwrap_or_else(|error| panic!("--format {name}: {error}"));
            assert_eq!(
                command.global_flags.format,
                Some(expected),
                "--format {name}"
            );
            let config: Format = serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_eq!(config, expected, "profile default format {name}");
        }
        assert!(
            GolemCliCommand::try_parse_from(["golem", "--format", "pretty-text", "build"]).is_err()
        );
    }

    #[test]
    fn command_debug_assert() {
        GolemCliCommand::command().debug_assert();
    }

    fn parse_oplog(extra: &[&str]) -> Result<GolemCliCommand, clap::Error> {
        GolemCliCommand::try_parse_from(
            ["golem", "agent", "oplog", "A(\"x\")"]
                .into_iter()
                .chain(extra.iter().copied()),
        )
    }

    fn oplog_export_args(command: GolemCliCommand) -> crate::command::shared_args::OplogExportArgs {
        match command.subcommand {
            GolemCliSubcommand::Agent {
                subcommand: crate::command::worker::AgentSubcommand::Oplog { export, .. },
            } => export,
            _ => panic!("expected agent oplog"),
        }
    }

    #[test]
    fn oplog_keep_flags_and_max_entry_bytes_require_obfuscate() {
        for flag in [
            vec!["--keep-scalars"],
            vec!["--keep-shape"],
            vec!["--keep-error-text"],
            vec!["--max-entry-bytes", "10"],
        ] {
            let error = parse_oplog(&flag).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{flag:?}"
            );
            let with_obfuscate: Vec<&str> = flag.iter().copied().chain(["--obfuscate"]).collect();
            assert!(parse_oplog(&with_obfuscate).is_ok(), "{flag:?}");
        }
        let plain = oplog_export_args(parse_oplog(&[]).unwrap());
        assert!(!plain.obfuscate);
        let export = oplog_export_args(parse_oplog(&["--obfuscate"]).unwrap());
        assert!(export.obfuscate);
        assert_eq!(export.max_entry_bytes, 16_777_216);
        assert!(!export.keep_scalars && !export.keep_shape && !export.keep_error_text);
    }

    #[test]
    fn oplog_max_entry_bytes_with_follow_rpc_only() {
        let export =
            oplog_export_args(parse_oplog(&["--follow-rpc", "--max-entry-bytes", "1024"]).unwrap());
        assert_eq!(export.follow_rpc, Some(1));
        assert!(!export.obfuscate);
        assert_eq!(export.max_entry_bytes, 1024);
        let error = parse_oplog(&["--max-entry-bytes", "1024"]).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(parse_oplog(&["--max-entry-bytes", "1024", "--obfuscate"]).is_ok());
        assert!(parse_oplog(&["--max-entry-bytes", "1024", "--obfuscate", "--follow-rpc"]).is_ok());
    }

    #[test]
    fn oplog_omit_payloads_conflicts_with_follow_rpc() {
        for flag in ["--omit-payloads", "--show-claims", "--page"] {
            let error = parse_oplog(&[flag, "--follow-rpc"]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{flag}"
            );
        }
    }

    #[test]
    fn oplog_keep_flags_need_obfuscate_with_follow_rpc() {
        for flag in ["--keep-scalars", "--keep-shape", "--keep-error-text"] {
            let error = parse_oplog(&["--follow-rpc", flag]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{flag}"
            );
            assert!(
                parse_oplog(&["--follow-rpc", flag, "--obfuscate"]).is_ok(),
                "{flag}"
            );
        }
    }

    #[test]
    fn oplog_follow_rpc_conflicts_with_html_and_serve() {
        for extra in [vec!["--html", "report.html"], vec!["--serve"]] {
            for obfuscate in [false, true] {
                let mut args = vec!["--follow-rpc"];
                args.extend(extra.iter().copied());
                if obfuscate {
                    args.push("--obfuscate");
                }
                let error = parse_oplog(&args).unwrap_err();
                assert_eq!(
                    error.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{args:?}"
                );
            }
        }
    }

    #[test]
    fn oplog_follow_rpc_parses_depth() {
        assert_eq!(
            oplog_export_args(parse_oplog(&[]).unwrap()).follow_rpc,
            None
        );
        assert_eq!(
            oplog_export_args(parse_oplog(&["--follow-rpc"]).unwrap()).follow_rpc,
            Some(1)
        );
        assert_eq!(
            oplog_export_args(parse_oplog(&["--follow-rpc=3"]).unwrap()).follow_rpc,
            Some(3)
        );
        let before_address = GolemCliCommand::try_parse_from([
            "golem",
            "agent",
            "oplog",
            "--follow-rpc",
            "Agent(\"x\")",
        ])
        .unwrap();
        match before_address.subcommand {
            GolemCliSubcommand::Agent {
                subcommand:
                    crate::command::worker::AgentSubcommand::Oplog {
                        agent_id, export, ..
                    },
            } => {
                assert_eq!(export.follow_rpc, Some(1));
                assert!(
                    format!("{:?}", agent_id.agent_id).contains("Agent(\\\"x\\\")"),
                    "{agent_id:?}"
                );
            }
            _ => panic!("expected agent oplog"),
        }
        let export =
            oplog_export_args(parse_oplog(&["--follow-rpc=2", "--max-agents", "100"]).unwrap());
        assert_eq!(export.max_agents, Some(100));
        for bad in ["0", "101"] {
            let error = parse_oplog(&["--follow-rpc", "--max-agents", bad]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{bad}"
            );
        }
        let error = parse_oplog(&["--max-agents", "5"]).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn oplog_omit_payloads_and_page_conflict_with_obfuscate() {
        for flag in ["--omit-payloads", "--page"] {
            let error = parse_oplog(&[flag, "--obfuscate"]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{flag}"
            );
            assert!(parse_oplog(&[flag]).is_ok(), "{flag}");
        }
    }

    #[test]
    fn oplog_show_claims_conflicts_only_with_the_export() {
        // An export never shows claims.
        for export in ["--obfuscate", "--follow-rpc"] {
            let error = parse_oplog(&["--show-claims", export]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        // Every other output of the oplog takes the flag: the text and structured output, one
        // page, a search, the HTML export and the live viewer.
        for allowed in [
            vec!["--show-claims"],
            vec!["--show-claims", "--page"],
            vec!["--show-claims", "--query", "error"],
            vec!["--show-claims", "--html", "report.html"],
            vec!["--show-claims", "--serve"],
        ] {
            assert!(parse_oplog(&allowed).is_ok(), "{allowed:?}");
        }
    }

    #[test]
    fn invocation_get_accepts_claims_but_not_obfuscation() {
        let args = [
            "golem",
            "invocation",
            "get",
            "report.00000000-0000-0000-0000-000000000001",
            "--show-claims",
        ];
        assert!(GolemCliCommand::try_parse_from(args).is_ok());
        let error =
            GolemCliCommand::try_parse_from(args.into_iter().chain(["--obfuscate"])).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn oplog_obfuscate_parses_with_from_query_html_serve() {
        for extra in [
            vec!["--from", "5"],
            vec!["--query", "error"],
            vec!["--html", "report.html", "--open"],
            vec!["--serve", "--port", "0", "--no-open"],
            vec![
                "--keep-scalars",
                "--keep-shape",
                "--keep-error-text",
                "--max-entry-bytes",
                "400000",
            ],
        ] {
            let args: Vec<&str> = extra.iter().copied().chain(["--obfuscate"]).collect();
            let export = oplog_export_args(parse_oplog(&args).unwrap_or_else(|e| {
                panic!("{args:?}: {e}");
            }));
            assert!(export.obfuscate);
        }
        assert!(parse_oplog(&["--obfuscate", "--from", "5", "--query", "x"]).is_err());
        assert!(parse_oplog(&["--obfuscate", "--html", "a.html", "--serve"]).is_err());
    }

    #[test]
    fn terminology_synonyms_select_the_existing_commands() {
        for (old, new) in [
            (vec!["agent", "list"], vec!["actor", "list"]),
            (vec!["agent-type", "list"], vec!["actor-type", "list"]),
            (vec!["tool", "list"], vec!["function", "list"]),
            (
                vec!["tool", "middleware", "list"],
                vec!["function", "middleware", "list"],
            ),
            (vec!["update-agents"], vec!["update-actors"]),
            (vec!["redeploy-agents"], vec!["redeploy-actors"]),
            (
                vec!["component", "update-agents"],
                vec!["component", "update-actors"],
            ),
            (
                vec!["component", "redeploy-agents"],
                vec!["component", "redeploy-actors"],
            ),
            (
                vec!["deploy", "--update-agents", "manual"],
                vec!["deploy", "--update-actors", "manual"],
            ),
            (
                vec!["deploy", "--redeploy-agents"],
                vec!["deploy", "--redeploy-actors"],
            ),
            (
                vec!["generate-bridge", "--agent-type-name", "Counter"],
                vec!["generate-bridge", "--actor-type-name", "Counter"],
            ),
            (
                vec!["card", "list", "--agent", "Counter(1)"],
                vec!["card", "list", "--actor", "Counter(1)"],
            ),
            (
                vec!["card", "list", "--include-agent-initials"],
                vec!["card", "list", "--include-actor-initials"],
            ),
            (
                vec!["account", "limits", "set", "--max-storage-per-agent", "123"],
                vec!["account", "limits", "set", "--max-storage-per-actor", "123"],
            ),
            (
                vec!["account", "limits", "unset", "--max-memory-per-agent"],
                vec!["account", "limits", "unset", "--max-memory-per-actor"],
            ),
            (
                vec!["ssh", "Counter(1)", "--tool", "bash"],
                vec!["ssh", "Counter(1)", "--function", "bash"],
            ),
            (
                vec![
                    "tool",
                    "invoke",
                    "--agent",
                    "Counter(1)",
                    "bash",
                    "--",
                    "run",
                    "--actor",
                ],
                vec![
                    "function",
                    "invoke",
                    "--actor",
                    "Counter(1)",
                    "bash",
                    "--",
                    "run",
                    "--actor",
                ],
            ),
        ] {
            let parse = |args: &[&str]| {
                GolemCliCommand::try_parse_from(
                    ["golem", "--format", "json"]
                        .into_iter()
                        .chain(args.iter().copied()),
                )
                .unwrap_or_else(|error| panic!("{args:?}: {error}"))
            };
            let old = parse(&old);
            let new = parse(&new);
            assert_eq!(format!("{old:?}"), format!("{new:?}"));
            assert_eq!(new.global_flags.format, Some(Format::Json));
        }
    }

    #[test]
    fn terminology_synonyms_preserve_argument_conflicts() {
        for args in [
            vec!["deploy", "--update-agents", "auto", "--redeploy-actors"],
            vec!["deploy", "--update-actors", "auto", "--reset"],
            vec![
                "deploy",
                "--update-agents",
                "auto",
                "--update-actors",
                "manual",
            ],
            vec![
                "invocation",
                "get",
                "Counter(1).k",
                "--agent",
                "Counter(1)",
                "--idempotency-key",
                "k",
            ],
            vec!["card", "list", "--actor", "Counter(1)", "--include-root"],
        ] {
            let error =
                GolemCliCommand::try_parse_from(["golem"].into_iter().chain(args.iter().copied()))
                    .unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{args:?}"
            );
        }
    }

    #[test]
    fn actor_and_function_spellings_are_canonical_in_help() {
        let root = GolemCliCommand::command();
        let find = |path: &[&str]| {
            path.iter().fold(&root, |command, name| {
                command
                    .find_subcommand(name)
                    .unwrap_or_else(|| panic!("{path:?}"))
            })
        };
        for (path, old) in [
            (vec!["actor"], "agent"),
            (vec!["actor-type"], "agent-type"),
            (vec!["function"], "tool"),
            (vec!["update-actors"], "update-agents"),
            (vec!["redeploy-actors"], "redeploy-agents"),
            (vec!["component", "update-actors"], "update-agents"),
            (vec!["component", "redeploy-actors"], "redeploy-agents"),
        ] {
            let command = find(&path);
            assert_eq!(command.get_name(), *path.last().unwrap());
            assert_eq!(command.get_visible_aliases().count(), 0, "{path:?}");
            assert!(
                command.get_all_aliases().any(|alias| alias == old),
                "{path:?}"
            );
        }
        #[allow(unused_mut)]
        let mut flags = vec![
            (
                vec!["generate-bridge"],
                "actor-type-name",
                "agent-type-name",
            ),
            (vec!["ssh"], "function", "tool"),
            (vec!["deploy"], "update-actors", "update-agents"),
            (vec!["deploy"], "redeploy-actors", "redeploy-agents"),
            (vec!["function", "invoke"], "actor", "agent"),
            (vec!["card", "list"], "actor", "agent"),
            (
                vec!["card", "list"],
                "include-actor-initials",
                "include-agent-initials",
            ),
            (
                vec!["account", "limits", "set"],
                "max-storage-per-actor",
                "max-storage-per-agent",
            ),
            (
                vec!["account", "limits", "set"],
                "max-memory-per-actor",
                "max-memory-per-agent",
            ),
            (
                vec!["account", "limits", "unset"],
                "max-storage-per-actor",
                "max-storage-per-agent",
            ),
            (vec!["invocation", "get"], "actor", "agent"),
            (vec!["invocation", "get"], "function", "tool"),
            (vec!["invocation", "list"], "actor", "agent"),
            (vec!["config", "list"], "actor-type", "agent-type"),
        ];
        #[cfg(feature = "server-commands")]
        flags.push((
            vec!["server", "run"],
            "actor-filesystem-root",
            "agent-filesystem-root",
        ));
        for (path, new, old) in flags {
            let command = find(&path);
            let arg = command
                .get_arguments()
                .find(|arg| arg.get_long() == Some(new))
                .unwrap_or_else(|| panic!("{path:?} --{new}"));
            assert!(
                arg.get_all_aliases().unwrap_or_default().contains(&old),
                "{path:?} --{old}"
            );
            let help = command.clone().render_long_help().to_string();
            assert!(help.contains(&format!("--{new}")), "{path:?}:\n{help}");
            assert!(!help.contains(&format!("--{old} ")), "{path:?}:\n{help}");
        }
        let help = root.clone().render_help().to_string();
        for old in [
            "agent ",
            "agent-type ",
            "tool ",
            "update-agents ",
            "redeploy-agents ",
        ] {
            assert!(
                !help.lines().any(|line| line.trim_start().starts_with(old)),
                "{old}:\n{help}"
            );
        }
    }

    #[test]
    fn terminology_synonyms_preserve_partial_help() {
        use super::{GolemCliCommandParseResult, GolemCliCommandPartialMatch};
        for name in ["agent", "actor"] {
            let parsed = GolemCliCommand::try_parse_from_lenient(["golem", name, "invoke"], false);
            assert!(matches!(
                parsed,
                GolemCliCommandParseResult::ErrorWithPartialMatch {
                    partial_match: GolemCliCommandPartialMatch::AgentInvokeMissingAgentName,
                    ..
                }
            ));
            let parsed = GolemCliCommand::try_parse_from_lenient(["golem", name, "--help"], false);
            assert!(matches!(
                parsed,
                GolemCliCommandParseResult::ErrorWithPartialMatch {
                    partial_match: GolemCliCommandPartialMatch::AgentHelp,
                    ..
                }
            ));
        }
        let help = GolemCliCommand::command().render_long_help().to_string();
        assert!(!help.contains("[aliases:"));
    }

    #[test]
    fn tool_commands_follow_deployment_release_and_grant_hierarchy() {
        for args in [
            vec!["golem", "tool", "list"],
            vec!["golem", "tool", "get", "grep"],
            vec!["golem", "tool", "release", "list"],
            vec![
                "golem",
                "tool",
                "grant",
                "create",
                "--release-id",
                "00000000-0000-0000-0000-000000000001",
            ],
            vec!["golem", "tool", "grant", "list"],
            vec![
                "golem",
                "tool",
                "grant",
                "get",
                "00000000-0000-0000-0000-000000000001",
            ],
            vec![
                "golem",
                "tool",
                "grant",
                "delete",
                "00000000-0000-0000-0000-000000000001",
            ],
            vec![
                "golem",
                "tool",
                "grant",
                "restore",
                "00000000-0000-0000-0000-000000000001",
            ],
        ] {
            assert!(
                GolemCliCommand::try_parse_from(args.clone()).is_ok(),
                "failed to parse {args:?}"
            );
        }

        assert!(GolemCliCommand::try_parse_from(["golem", "environment", "tool", "list"]).is_err());
    }

    #[test]
    fn tool_invoke_enforces_live_io_argument_ownership() {
        let base = ["golem", "tool", "invoke", "native"];
        assert!(GolemCliCommand::try_parse_from(base).is_ok());
        assert!(
            GolemCliCommand::try_parse_from(
                base.into_iter().chain(["--component", "example:component"])
            )
            .is_err()
        );
        for suffix in [
            &["--trigger", "--stdin", "-"][..],
            &["--trigger", "--stdout"][..],
            &["--trigger", "--stderr"][..],
            &["--lookup"][..],
            &["--output", "result.bin"][..],
            &["--stderr-output", "errors.bin"][..],
        ] {
            assert!(
                GolemCliCommand::try_parse_from(base.into_iter().chain(suffix.iter().copied()))
                    .is_err(),
                "unexpectedly accepted {suffix:?}"
            );
        }
        assert!(
            GolemCliCommand::try_parse_from(base.into_iter().chain([
                "--stdin",
                "-",
                "--stdout",
                "--output",
                "result.bin",
                "--stderr",
                "--stderr-output",
                "errors.bin"
            ]))
            .is_ok()
        );
    }

    #[test]
    fn secret_value_options_are_mutually_exclusive() {
        let create = ["golem", "secret", "create", "apiKey", "--type", "String"];
        let update = ["golem", "secret", "update", "apiKey"];
        for (base, options) in [
            (&create[..], ["--value=x", "--value-stdin", "--no-value"]),
            (&update[..], ["--value=x", "--value-stdin", "--unset"]),
        ] {
            assert!(
                GolemCliCommand::try_parse_from(base.iter().copied()).is_ok(),
                "unexpectedly rejected {base:?} without a value option"
            );
            for option in options {
                assert!(
                    GolemCliCommand::try_parse_from(base.iter().copied().chain([option])).is_ok(),
                    "unexpectedly rejected {base:?} with {option}"
                );
            }
            for (i, first) in options.iter().enumerate() {
                for second in &options[i + 1..] {
                    assert!(
                        GolemCliCommand::try_parse_from(
                            base.iter().copied().chain([*first, *second])
                        )
                        .is_err(),
                        "unexpectedly accepted {base:?} with {first} and {second}"
                    );
                }
            }
        }
    }

    #[test]
    fn secret_create_replace_on_type_change_requires_update_existing() {
        let base = ["golem", "secret", "create", "apiKey", "--type", "String"];
        assert!(
            GolemCliCommand::try_parse_from(base.into_iter().chain(["--replace-on-type-change"]))
                .is_err()
        );
        assert!(
            GolemCliCommand::try_parse_from(
                base.into_iter()
                    .chain(["--update-existing", "--replace-on-type-change"])
            )
            .is_ok()
        );
    }

    #[test]
    fn tool_invoke_passes_tool_options_after_separator_unchanged() {
        let parsed = GolemCliCommand::try_parse_from([
            "golem", "tool", "invoke", "--stdout", "native", "--", "query", "--stdout", "--help",
            "-vv", "--", "-file",
        ])
        .unwrap();
        let GolemCliSubcommand::Tool {
            subcommand: crate::command::tool::ToolSubcommand::Invoke(args),
        } = parsed.subcommand
        else {
            panic!()
        };
        assert!(args.stdout);
        assert_eq!(
            args.tool_args,
            ["query", "--stdout", "--help", "-vv", "--", "-file"]
        );
        assert!(
            GolemCliCommand::try_parse_from(["golem", "tool", "invoke", "native", "query",])
                .is_err()
        );
    }

    #[test]
    fn all_commands_and_args_has_doc() {
        fn collect_docs(
            path: &mut Vec<String>,
            doc_by_cmd_path: &mut BTreeMap<String, Option<StyledStr>>,
            command: &Command,
        ) {
            path.push(command.get_name().to_string());
            let key = path.iter().join(" ");

            doc_by_cmd_path.insert(key.clone(), command.get_about().cloned());

            for arg in command.get_arguments() {
                doc_by_cmd_path.insert(
                    if arg.is_positional() {
                        format!("{} |{}|", key, arg.get_id().to_string().to_uppercase())
                    } else {
                        format!("{} --{}", key, arg.get_id())
                    },
                    arg.get_help().cloned(),
                );
            }

            for subcommand in command.get_subcommands() {
                collect_docs(path, doc_by_cmd_path, subcommand);
            }

            path.pop();
        }

        let mut path = vec![];
        let mut doc_by_cmd_path = BTreeMap::new();
        collect_docs(&mut path, &mut doc_by_cmd_path, &GolemCliCommand::command());

        let elems_without_about = doc_by_cmd_path
            .into_iter()
            .filter_map(|(path, about)| about.is_none().then_some(path))
            .collect::<Vec<_>>();

        assert!(
            elems_without_about.is_empty(),
            "\n{}",
            elems_without_about.join("\n")
        );
    }

    #[test]
    fn invalid_arg_matchers_are_using_valid_commands_and_args_names() {
        fn collect_positional_args(
            path: &mut Vec<String>,
            positional_args_by_cmd: &mut BTreeMap<String, BTreeSet<String>>,
            command: &Command,
        ) {
            path.push(command.get_name().to_string());
            let key = path.iter().join(" ");

            positional_args_by_cmd.insert(
                key,
                command
                    .get_arguments()
                    .filter(|arg| arg.is_positional())
                    .map(|arg| arg.get_id().to_string())
                    .collect(),
            );

            for subcommand in command.get_subcommands() {
                collect_positional_args(path, positional_args_by_cmd, subcommand);
            }

            path.pop();
        }

        let mut path = vec![];
        let mut positional_args_by_cmd = BTreeMap::new();

        collect_positional_args(
            &mut path,
            &mut positional_args_by_cmd,
            &GolemCliCommand::command(),
        );

        let bad_matchers = GolemCliCommand::invalid_arg_matchers()
            .into_iter()
            .filter_map(|matcher| {
                let cmd_path = format!("golem-cli {}", matcher.subcommands.iter().join(" "));

                let Some(args) = positional_args_by_cmd.get(&cmd_path) else {
                    return Some(("command not found".to_string(), matcher));
                };

                let missing_arg = [matcher.missing_positional_arg];

                let bad_args = matcher
                    .found_positional_args
                    .iter()
                    .chain(&missing_arg)
                    .filter(|&&arg| !args.contains(arg))
                    .collect::<Vec<_>>();

                if !bad_args.is_empty() {
                    return Some((
                        format!("args not found: {}", bad_args.into_iter().join(", ")),
                        matcher,
                    ));
                }

                None
            })
            .collect::<Vec<_>>();

        assert!(
            bad_matchers.is_empty(),
            "\n{}",
            bad_matchers
                .into_iter()
                .map(|(error, matcher)| format!("error: {error}\nmatcher: {matcher:?}\n"))
                .join("\n")
        )
    }

    #[test]
    fn no_overlapping_flags() {
        fn collect_flags(
            path: &mut Vec<String>,
            flags_by_cmd_path: &mut BTreeMap<String, Vec<String>>,
            global_flags: &mut Vec<String>,
            command: &Command,
        ) {
            path.push(command.get_name().to_string());
            let key = path.iter().join(" ");

            let mut cmd_flag_names = Vec::<String>::new();
            for arg in command.get_arguments() {
                let mut arg_flag_names = Vec::<String>::new();
                if arg.is_positional() {
                    continue;
                }

                arg_flag_names.extend(
                    arg.get_long_and_visible_aliases()
                        .into_iter()
                        .flatten()
                        .map(|s| s.to_string()),
                );
                arg_flag_names.extend(
                    arg.get_short_and_visible_aliases()
                        .into_iter()
                        .flatten()
                        .map(|s| s.to_string()),
                );

                if arg.is_global_set() {
                    global_flags.extend(arg_flag_names);
                } else {
                    cmd_flag_names.extend(arg_flag_names);
                }
            }

            flags_by_cmd_path.insert(key, cmd_flag_names);

            for subcommand in command.get_subcommands() {
                collect_flags(path, flags_by_cmd_path, global_flags, subcommand);
            }

            path.pop();
        }

        let mut path = vec![];
        let mut flags_by_cmd_path = BTreeMap::<String, Vec<String>>::new();
        let mut global_flags = Vec::<String>::new();
        collect_flags(
            &mut path,
            &mut flags_by_cmd_path,
            &mut global_flags,
            &GolemCliCommand::command(),
        );

        let commands_with_conflicting_flags = flags_by_cmd_path
            .into_iter()
            .map(|(path, flags)| {
                (
                    path,
                    flags
                        .into_iter()
                        .chain(global_flags.iter().cloned())
                        .counts()
                        .into_iter()
                        .filter(|(_, count)| *count > 1)
                        .collect::<Vec<_>>(),
                )
            })
            .filter(|(_, flags)| !flags.is_empty())
            .collect::<Vec<_>>();

        assert!(
            commands_with_conflicting_flags.is_empty(),
            "\n{}",
            commands_with_conflicting_flags
                .iter()
                .map(|e| format!("{e:?}"))
                .join("\n")
        );
    }

    #[test]
    #[allow(clippy::print_stdout)]
    fn builtin_app_subcommands_no_panic() {
        println!("{:?}", builtin_exec_subcommands())
    }

    #[test]
    fn update_agents_accepts_auto_as_update_mode_alias() {
        use crate::model::agent::AgentUpdateMode;
        use clap::Parser;

        let result =
            GolemCliCommand::try_parse_from(["golem", "update-agents", "--update-mode", "auto"]);
        assert!(
            result.is_ok(),
            "Failed to parse --update-mode auto: {:?}",
            result.err()
        );
        let cmd = result.unwrap();
        match cmd.subcommand {
            GolemCliSubcommand::UpdateAgents { update_mode, .. } => {
                assert_eq!(update_mode, AgentUpdateMode::Automatic);
            }
            _ => panic!("Expected UpdateAgents subcommand"),
        }
    }

    #[test]
    fn update_agents_accepts_automatic_as_update_mode() {
        use crate::model::agent::AgentUpdateMode;
        use clap::Parser;

        let result = GolemCliCommand::try_parse_from([
            "golem",
            "update-agents",
            "--update-mode",
            "automatic",
        ]);
        assert!(
            result.is_ok(),
            "Failed to parse --update-mode automatic: {:?}",
            result.err()
        );
        let cmd = result.unwrap();
        match cmd.subcommand {
            GolemCliSubcommand::UpdateAgents { update_mode, .. } => {
                assert_eq!(update_mode, AgentUpdateMode::Automatic);
            }
            _ => panic!("Expected UpdateAgents subcommand"),
        }
    }

    #[test]
    fn account_usage_show_parses_period_and_account_id() {
        let account_id = "00000000-0000-0000-0000-000000000001";
        let command = GolemCliCommand::try_parse_from([
            "golem",
            "account",
            "usage",
            "show",
            "--period",
            "2026-07",
            "--account-id",
            account_id,
        ])
        .unwrap();

        match command.subcommand {
            GolemCliSubcommand::Account {
                subcommand:
                    AccountSubcommand::Usage {
                        subcommand:
                            AccountUsageSubcommand::Show {
                                account: selected_account_id,
                                period,
                            },
                    },
            } => {
                assert_eq!(
                    selected_account_id.account_id.unwrap().to_string(),
                    account_id
                );
                assert_eq!(period.unwrap().to_string(), "2026-07");
            }
            _ => panic!("Expected account usage show command"),
        }
    }

    #[test]
    fn account_usage_history_parses_default_and_last() {
        let default_command =
            GolemCliCommand::try_parse_from(["golem", "account", "usage", "history"]).unwrap();
        let last_command = GolemCliCommand::try_parse_from([
            "golem", "account", "usage", "history", "--last", "3",
        ])
        .unwrap();

        match default_command.subcommand {
            GolemCliSubcommand::Account {
                subcommand:
                    AccountSubcommand::Usage {
                        subcommand: AccountUsageSubcommand::History { last, .. },
                    },
            } => assert_eq!(last, 6),
            _ => panic!("Expected account usage history command"),
        }

        match last_command.subcommand {
            GolemCliSubcommand::Account {
                subcommand:
                    AccountSubcommand::Usage {
                        subcommand: AccountUsageSubcommand::History { last, .. },
                    },
            } => assert_eq!(last, 3),
            _ => panic!("Expected account usage history command"),
        }
    }

    #[test]
    fn account_limits_show_set_and_unset_parse() {
        let show_command =
            GolemCliCommand::try_parse_from(["golem", "account", "limits", "show"]).unwrap();
        let set_command = GolemCliCommand::try_parse_from([
            "golem",
            "account",
            "limits",
            "set",
            "--max-storage-per-agent",
            "1048576",
        ])
        .unwrap();
        let unset_command = GolemCliCommand::try_parse_from([
            "golem",
            "account",
            "limits",
            "unset",
            "--max-storage-per-agent",
        ])
        .unwrap();
        let memory_command = GolemCliCommand::try_parse_from([
            "golem",
            "account",
            "limits",
            "set",
            "--max-memory-per-agent",
            "2097152",
        ])
        .unwrap();
        let multiple_limits = GolemCliCommand::try_parse_from([
            "golem",
            "account",
            "limits",
            "set",
            "--max-storage-per-agent",
            "1048576",
            "--max-memory-per-agent",
            "2097152",
        ]);
        let missing_limit = GolemCliCommand::try_parse_from(["golem", "account", "limits", "set"]);
        let multiple_unset_limits = GolemCliCommand::try_parse_from([
            "golem",
            "account",
            "limits",
            "unset",
            "--max-storage-per-agent",
            "--max-memory-per-agent",
        ]);

        assert!(matches!(
            show_command.subcommand,
            GolemCliSubcommand::Account {
                subcommand: AccountSubcommand::Limits {
                    subcommand: AccountLimitsSubcommand::Show { .. },
                },
            }
        ));
        assert!(matches!(
            set_command.subcommand,
            GolemCliSubcommand::Account {
                subcommand: AccountSubcommand::Limits {
                    subcommand: AccountLimitsSubcommand::Set {
                        max_storage_per_agent: Some(1_048_576),
                        ..
                    },
                },
            }
        ));
        assert!(matches!(
            unset_command.subcommand,
            GolemCliSubcommand::Account {
                subcommand: AccountSubcommand::Limits {
                    subcommand: AccountLimitsSubcommand::Unset { .. },
                },
            }
        ));
        assert!(matches!(
            memory_command.subcommand,
            GolemCliSubcommand::Account {
                subcommand: AccountSubcommand::Limits {
                    subcommand: AccountLimitsSubcommand::Set {
                        max_storage_per_agent: None,
                        max_memory_per_agent: Some(2_097_152),
                        ..
                    },
                },
            }
        ));
        assert!(multiple_limits.is_err());
        assert!(missing_limit.is_err());
        assert!(multiple_unset_limits.is_err());
    }

    #[test]
    fn account_usage_show_rejects_invalid_period() {
        assert!(
            GolemCliCommand::try_parse_from([
                "golem", "account", "usage", "show", "--period", "2026-13",
            ])
            .is_err()
        );
    }

    #[test]
    fn shipped_account_limit_examples_use_supported_arguments() {
        for text in [
            crate::command_examples::ACCOUNT_LIMITS_SET,
            crate::command_examples::ACCOUNT_LIMITS_UNSET,
            include_str!("../../../docs/src/content/next/cli/account-usage.mdx"),
        ] {
            for line in text.lines().map(str::trim).filter(|line| {
                line.starts_with("golem-cli account limits ")
                    || line.starts_with("golem account limits ")
            }) {
                GolemCliCommand::try_parse_from(line.split_whitespace())
                    .unwrap_or_else(|error| panic!("invalid shipped example {line:?}: {error}"));
            }
        }
    }

    #[test]
    fn account_limits_set_rejects_invalid_storage_size() {
        assert!(
            GolemCliCommand::try_parse_from([
                "golem",
                "account",
                "limits",
                "set",
                "--max-storage-per-agent",
                "not-a-size",
            ])
            .is_err()
        );
    }

    #[test]
    fn account_scopes_accept_email_or_id_and_reject_both() {
        let account_id = "00000000-0000-0000-0000-000000000001";
        let commands: &[&[&str]] = &[
            &["account", "get"],
            &["account", "update", "new-name"],
            &["account", "delete"],
            &["account", "usage", "show"],
            &["account", "usage", "history"],
            &["account", "limits", "show"],
            &[
                "account",
                "limits",
                "set",
                "--max-storage-per-agent",
                "1024",
            ],
            &["account", "limits", "unset", "--max-storage-per-agent"],
            &["account", "permission-share", "list"],
            &["account", "permission-share", "get-by-name", "share"],
            &[
                "account",
                "permission-share",
                "new",
                "target@example.com",
                "share",
            ],
            &["plugin", "list"],
            &["plugin", "register", "-"],
            &["card", "list"],
        ];

        for command in commands {
            let base = std::iter::once("golem").chain(command.iter().copied());
            assert!(
                GolemCliCommand::try_parse_from(
                    base.clone().chain(["--account", "owner@example.com"])
                )
                .is_ok(),
                "email scope failed for {command:?}"
            );
            assert!(
                GolemCliCommand::try_parse_from(base.clone().chain(["--account-id", account_id]))
                    .is_ok(),
                "ID scope failed for {command:?}"
            );
            assert!(
                GolemCliCommand::try_parse_from(base.chain([
                    "--account",
                    "owner@example.com",
                    "--account-id",
                    account_id
                ]))
                .is_err(),
                "conflicting scope accepted for {command:?}"
            );
        }
    }

    #[test]
    fn plugin_identity_forms_are_complete_and_exclusive() {
        let id = "8fd5e4a2-9cab-4f8e-9d3a-1c2e4f567890";
        for action in ["get", "unregister"] {
            assert!(
                GolemCliCommand::try_parse_from(["golem", "plugin", action, "name", "1.0.0"])
                    .is_ok()
            );
            assert!(
                GolemCliCommand::try_parse_from(["golem", "plugin", action, "--id", id]).is_ok()
            );
            assert!(GolemCliCommand::try_parse_from(["golem", "plugin", action, "name"]).is_err());
            assert!(GolemCliCommand::try_parse_from(["golem", "plugin", action, id]).is_err());
            assert!(
                GolemCliCommand::try_parse_from([
                    "golem", "plugin", action, "name", "1.0.0", "--id", id
                ])
                .is_err()
            );
            assert!(
                GolemCliCommand::try_parse_from([
                    "golem",
                    "plugin",
                    action,
                    "--id",
                    id,
                    "--account",
                    "owner@example.com"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn card_agent_conflicts_with_account_scope_and_include_filters() {
        assert!(
            GolemCliCommand::try_parse_from([
                "golem",
                "card",
                "list",
                "--agent",
                "shopping-cart/123"
            ])
            .is_ok()
        );
        for conflicting in [
            "--account",
            "--account-id",
            "--include-root",
            "--include-permission-shares",
            "--include-environment-defaults",
            "--include-agent-initials",
        ] {
            let mut args = vec![
                "golem",
                "card",
                "list",
                "--agent",
                "shopping-cart/123",
                conflicting,
            ];
            if conflicting == "--account" {
                args.push("owner@example.com");
            } else if conflicting == "--account-id" {
                args.push("00000000-0000-0000-0000-000000000001");
            }
            assert!(
                GolemCliCommand::try_parse_from(args).is_err(),
                "accepted --agent with {conflicting}"
            );
        }
    }

    #[test]
    fn help_targets_to_subcommands_uses_valid_subcommands() {
        for target in ShowClapHelpTarget::iter() {
            let command = GolemCliCommand::command();
            let mut command = &command;
            let subcommands = help_target_to_subcommand_names(target);
            for subcommand in &subcommands {
                match command.find_subcommand(subcommand) {
                    Some(subcommand) => command = subcommand,
                    None => {
                        panic!("Invalid help target: {target}, {subcommands:?}, {subcommand}");
                    }
                }
            }
        }
    }

    fn post_deploy_args(
        update_agents: Option<AgentUpdateMode>,
        redeploy_agents: bool,
        reset: bool,
    ) -> PostDeployArgs {
        PostDeployArgs {
            update_agents,
            redeploy_agents,
            reset,
        }
    }

    #[test]
    fn post_deploy_args_cli_update_mode_overrides_env_reset() {
        let cli_args = post_deploy_args(Some(AgentUpdateMode::Manual), false, false);
        let env_args = post_deploy_args(None, false, true);

        assert_eq!(
            cli_args.update_agents_mode(&env_args),
            Some(AgentUpdateMode::Manual)
        );
        assert!(!cli_args.delete_agents(&env_args));
        assert!(!cli_args.redeploy_agents(&env_args));
        assert!(!cli_args.allow_incompatible_changes(&env_args));
    }

    #[test]
    fn post_deploy_args_env_reset_enables_delete_and_incompatible_changes() {
        let cli_args = PostDeployArgs::none();
        let env_args = post_deploy_args(None, false, true);

        assert_eq!(cli_args.update_agents_mode(&env_args), None);
        assert!(cli_args.delete_agents(&env_args));
        assert!(cli_args.allow_incompatible_changes(&env_args));
        assert!(!cli_args.redeploy_agents(&env_args));
    }

    #[test]
    fn post_deploy_args_env_redeploy_does_not_delete_agents() {
        let cli_args = PostDeployArgs::none();
        let env_args = post_deploy_args(None, true, false);

        assert_eq!(cli_args.update_agents_mode(&env_args), None);
        assert!(cli_args.redeploy_agents(&env_args));
        assert!(!cli_args.delete_agents(&env_args));
        assert!(!cli_args.allow_incompatible_changes(&env_args));
    }

    fn agent_subcommand<'a>(args: impl IntoIterator<Item = &'a str>) -> AgentSubcommand {
        let command = GolemCliCommand::try_parse_from(["golem", "agent"].into_iter().chain(args))
            .unwrap_or_else(|error| panic!("{error}"));
        let GolemCliSubcommand::Agent { subcommand } = command.subcommand else {
            panic!("expected an agent command");
        };
        subcommand
    }

    #[test]
    fn agent_create_parses_keyed_idempotency_key_env_and_config() {
        let AgentSubcommand::Create {
            agent_id,
            keyed,
            idempotency_key,
            env,
            config,
        } = agent_subcommand([
            "create",
            r#"CounterAgent("c1")"#,
            "--keyed",
            "-i",
            "create-1",
            "-e",
            "FOO=bar",
            "--env",
            "EQ=a=b",
            "-c",
            "limits.max=10",
            "--config",
            r#"name="x""#,
        ])
        else {
            panic!("expected agent create");
        };
        assert_eq!(agent_id.agent_id.0, r#"CounterAgent("c1")"#);
        assert!(keyed);
        assert_eq!(idempotency_key.unwrap().value, "create-1");
        assert_eq!(
            env,
            vec![
                ("FOO".to_string(), "bar".to_string()),
                ("EQ".to_string(), "a=b".to_string())
            ]
        );
        assert_eq!(
            config
                .iter()
                .map(|entry| (entry.path.join("."), entry.value.0.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("limits.max".to_string(), serde_json::json!(10)),
                ("name".to_string(), serde_json::json!("x")),
            ]
        );

        let AgentSubcommand::Create {
            keyed,
            idempotency_key,
            env,
            config,
            ..
        } = agent_subcommand(["create", r#"CounterAgent("c1")"#])
        else {
            panic!("expected agent create");
        };
        assert!(!keyed);
        assert!(idempotency_key.is_none());
        assert!(env.is_empty());
        assert!(config.is_empty());

        let AgentSubcommand::Create {
            idempotency_key, ..
        } = agent_subcommand(["create", r#"CounterAgent("c1")"#, "--idempotency-key", "k"])
        else {
            panic!("expected agent create");
        };
        assert_eq!(idempotency_key.unwrap().value, "k");

        for invalid in [
            vec!["create"],
            vec!["create", r#"CounterAgent("c1")"#, "-e", "NO_EQUALS"],
            vec!["create", r#"CounterAgent("c1")"#, "-c", "path=not json"],
            vec!["new", r#"CounterAgent("c1")"#],
        ] {
            assert!(
                GolemCliCommand::try_parse_from(
                    ["golem", "agent"].into_iter().chain(invalid.clone())
                )
                .is_err(),
                "{invalid:?} must not parse"
            );
        }
    }

    #[test]
    fn agent_upsert_takes_only_an_address() {
        let AgentSubcommand::Upsert { agent_id } =
            agent_subcommand(["upsert", r#"CounterAgent("c1")"#])
        else {
            panic!("expected agent upsert");
        };
        assert_eq!(agent_id.agent_id.0, r#"CounterAgent("c1")"#);

        for invalid in [
            vec!["upsert"],
            vec!["upsert", r#"CounterAgent("c1")"#, "--keyed"],
            vec!["upsert", r#"CounterAgent("c1")"#, "-e", "FOO=bar"],
            vec!["upsert", r#"CounterAgent("c1")"#, "-c", "a=1"],
            vec!["upsert", r#"CounterAgent("c1")"#, "-i", "k"],
        ] {
            assert!(
                GolemCliCommand::try_parse_from(
                    ["golem", "agent"].into_iter().chain(invalid.clone())
                )
                .is_err(),
                "{invalid:?} must not parse"
            );
        }
    }

    #[test]
    fn agent_invoke_parses_the_expected_fingerprint() {
        let fingerprint = "0f8e2c3a-41d5-4b7e-9c2a-6d1e5f4a3b2c";
        let AgentSubcommand::Invoke {
            agent_id,
            function_name,
            expected_fingerprint,
            ..
        } = agent_subcommand([
            "invoke",
            "CounterAgent[00000007-0000-8000-8000-00000000002a]",
            "increment",
            "--expected-fingerprint",
            fingerprint,
        ])
        else {
            panic!("expected agent invoke");
        };
        assert_eq!(
            agent_id.agent_id.0,
            "CounterAgent[00000007-0000-8000-8000-00000000002a]"
        );
        assert_eq!(function_name, "increment");
        assert_eq!(
            expected_fingerprint,
            Some(uuid::Uuid::parse_str(fingerprint).unwrap())
        );

        let AgentSubcommand::Invoke {
            expected_fingerprint,
            ..
        } = agent_subcommand(["invoke", r#"CounterAgent("c1")"#, "increment"])
        else {
            panic!("expected agent invoke");
        };
        assert_eq!(expected_fingerprint, None);

        assert!(
            GolemCliCommand::try_parse_from([
                "golem",
                "agent",
                "invoke",
                r#"CounterAgent("c1")"#,
                "increment",
                "--expected-fingerprint",
                "not-a-uuid",
            ])
            .is_err()
        );
    }
}

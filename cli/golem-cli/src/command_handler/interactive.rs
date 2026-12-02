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
use crate::config::{AuthenticationConfig, Profile, ProfileConfig, ProfileName};
use crate::context::Context;
use crate::error::{
    HintError, InputRequired, NonSuccessfulExit, PromptAnswer, PromptKind, ShowClapHelpTarget,
};
use crate::log::{LogColorize, log_error, log_warn, log_warn_action, logln, message_for_output};
use crate::model::format::Format;
use crate::model::repl::ReplLanguage;
use anyhow::bail;
use colored::Colorize;
use golem_client::model::Account;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::application::ApplicationName;
use golem_common::model::card::CardId;
use golem_common::model::component::{ComponentName, ComponentRevision};
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentName;
use indoc::formatdoc;
use inquire::error::InquireResult;
use inquire::validator::{ErrorMessage, Validation};
use inquire::{
    Confirm, CustomType, InquireError, MultiSelect, Password, PasswordDisplayMode, Select, Text,
};
use itertools::Itertools;
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use strum::IntoEnumIterator;
use url::Url;

// NOTE: in the interactive handler is it okay to _read_ context (e.g. read selected component names)
//       but mutations of state or the app should be done in other handlers
pub struct InteractiveHandler {
    ctx: Arc<Context>,
}

impl InteractiveHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    // NOTE: static because happens during context construction
    pub fn confirm_manifest_profile_warning(yes: bool) -> anyhow::Result<bool> {
        confirm(
            yes,
            true,
            "Environments defined in the application manifest were loaded with warnings.\nDo you want to continue?",
            None,
        )
    }

    // NOTE: static because happens inside app context lock
    pub fn confirm_manifest_app_warning(yes: bool) -> anyhow::Result<bool> {
        confirm(
            yes,
            true,
            "Application manifest was loaded with warnings.\nDo you want to continue?",
            None,
        )
    }

    pub fn confirm_manifest_upgrade_plan_apply(yes: bool) -> anyhow::Result<bool> {
        confirm(
            yes,
            true,
            "The above application manifest upgrade steps will now be applied. Do you want to continue?",
            None,
        )
    }

    pub fn confirm_deploy_by_plan(
        &self,
        application_name: &ApplicationName,
        environment_name: &EnvironmentName,
        server_formatted: &str,
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            formatdoc! { "
                The above plan will be applied to the following environment:
                    Application Name: {}
                    Environment Name: {}
                    Server          : {}

                Do you want to continue the deployment?",
                application_name.0.log_color_highlight(),
                environment_name.0.log_color_highlight(),
                server_formatted.log_color_highlight(),
            },
            None,
        )
    }

    pub fn confirm_environment_deployment_options(&self) -> anyhow::Result<bool> {
        self.confirm(
            true,
            formatdoc! { "
                To continue the current command the deployments options must be updated!
                Do you want to apply the changes now?",
            },
            None,
        )
    }

    pub fn confirm_register_missing_domain(&self, domain: &Domain) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "The following domain is not registered for the environment: {}\nDo you want to register it?",
                domain.0.log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_staging_next_step(
        &self,
        operation: &str,
        name: impl AsRef<str>,
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "Continue with staging step ({operation} {})?",
                name.as_ref()
            ),
            None,
        )
    }

    pub fn confirm_auto_deploy_component(
        &self,
        component_name: &ComponentName,
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "Component {} was not found between deployed components, do you want to deploy the application, then continue?",
                component_name.0.log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_reset_http_api_defs(&self, rendered_steps: &[String]) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "Resetting HTTP API definitions will apply the following changes:\n{}\nDo you want to continue?",
                rendered_steps.iter().map(|s| format!(" - {s}")).collect::<Vec<_>>().join("\n")
            ),
            None,
        )
    }

    pub fn confirm_redeploy_agents(&self, number_of_agents: usize) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "Redeploying will {} then recreate {} agents(s), do you want to continue?",
                "delete".log_color_warn(),
                number_of_agents.to_string().log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_ignore_unused_agent_config(
        &self,
        grouped: &BTreeMap<AgentTypeName, Vec<String>>,
    ) -> anyhow::Result<bool> {
        let rendered = grouped
            .iter()
            .map(|(agent_type_name, keys)| {
                format!(
                    "{}:\n{}",
                    agent_type_name.0.log_color_highlight(),
                    keys.iter()
                        .map(|key| format!(" - {}", key.log_color_warn()))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        self.confirm(
            true,
            format!(
                concat!(
                    "The following agent config keys do not match any declared (non-secret) config path and will be ignored:\n\n",
                    "{}\n\n",
                    "Do you want to continue?"
                ),
                rendered
            ),
            None,
        )
    }

    pub fn confirm_ignore_unused_agent_secret_defaults(
        &self,
        paths: &[String],
    ) -> anyhow::Result<bool> {
        let rendered = paths
            .iter()
            .map(|path| format!(" - {}", path.log_color_warn()))
            .collect::<Vec<_>>()
            .join("\n");

        self.confirm(
            true,
            format!(
                concat!(
                    "The following secret default paths do not match any declared secret config path and will be ignored:\n\n",
                    "{}\n\n",
                    "Do you want to continue?"
                ),
                rendered
            ),
            None,
        )
    }

    pub fn confirm_deleting_agents(&self, number_of_agents: usize) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "{} {} agents(s), do you want to continue?",
                "Deleting".log_color_warn(),
                number_of_agents.to_string().log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_clean_local_server_data_dir(&self, data_dir: &Path) -> anyhow::Result<bool> {
        self.confirm(
            false,
            format!(
                "Permanently delete the local server data directory {} and all of its contents?",
                data_dir.display().to_string().log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_interrupt_ephemeral_agent(&self) -> anyhow::Result<bool> {
        self.confirm(
            false,
            "The target agent is ephemeral. Interrupting it will stop the current invocation and it cannot be resumed. Continue?",
            None,
        )
    }

    pub fn confirm_delete_agent(&self, agent: &str) -> anyhow::Result<bool> {
        self.confirm(
            false,
            formatdoc! { "
                Delete agent {}?

                This permanently deletes the agent with its oplog and files. For a keyed agent, a later invocation by its key creates a new agent with fresh state.",
                agent.log_color_highlight(),
            },
            None,
        )
    }

    pub fn confirm_simulate_crash(&self, agent: &str) -> anyhow::Result<bool> {
        self.confirm(
            false,
            formatdoc! { "
                Simulate a crash of agent {}?

                Its running instance stops. A durable agent then recovers from its oplog, and an external call that was in progress can be sent again. An ephemeral agent that is running cannot resume.",
                agent.log_color_highlight(),
            },
            None,
        )
    }

    pub fn confirm_revert_agent(
        &self,
        agent: &str,
        last_oplog_index: Option<u64>,
        number_of_invocations: Option<u64>,
    ) -> anyhow::Result<bool> {
        let target = match (last_oplog_index, number_of_invocations) {
            (Some(last_oplog_index), None) => {
                format!("keep oplog entries through index {last_oplog_index}")
            }
            (None, Some(number_of_invocations)) => {
                format!("remove the last {number_of_invocations} invocation(s)")
            }
            _ => unreachable!("clap requires exactly one revert target"),
        };

        self.confirm(
            false,
            formatdoc! { "
                Revert agent {} and {target}?

                This permanently discards recorded agent state after the revert target.
                External side effects already performed by reverted invocations may not be undone.",
                agent.log_color_highlight(),
            },
            None,
        )
    }

    pub fn confirm_reset_allow_incompatible_component_update(
        &self,
        component_name: &ComponentName,
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "Reset fallback detected an incompatible staged component update for {}. Retry with incompatible config checks disabled?",
                component_name.0.log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_reset_replace_incompatible_agent_secrets(
        &self,
        environment_name: &EnvironmentName,
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "Reset fallback detected incompatible agent secret types while deploying to {}. Retry deployment with incompatible secret replacement enabled?",
                environment_name.0.log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_replace_secret_with_different_type(&self, path: &str) -> anyhow::Result<bool> {
        self.confirm(
            false,
            format!(
                "Secret {} already exists with a different type. Delete it and create it again with the new type and value?",
                path.log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_update_to_current(
        &self,
        component_name: &ComponentName,
        agent: &str,
        target_revision: ComponentRevision,
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!("Agent {}/{} will be updated to the current component revision: {}. Do you want to continue?",
                    component_name.0.log_color_highlight(),
                    agent.log_color_highlight(),
                    target_revision.to_string().log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_delete_account(&self, account: &Account) -> anyhow::Result<bool> {
        self.confirm(
            false,
            format!(
                "Are you sure you want to delete the requested account? ({}, {})",
                account.name.log_color_highlight(),
                account.email.as_str().log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_delete_secret(&self, path: &str) -> anyhow::Result<bool> {
        self.confirm(
            false,
            format!(
                "Are you sure you want to delete secret {}? Agents using it will fail to read it.",
                path.log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_revoke_card(&self, card_id: CardId) -> anyhow::Result<bool> {
        self.confirm(
            false,
            format!(
                "Are you sure you want to revoke card {} and all of its descendants?",
                card_id.to_string().log_color_highlight()
            ),
            None,
        )
    }

    pub fn confirm_plugin_installation_changes(
        &self,
        component: &ComponentName,
        rendered_steps: &[String],
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!("The following changes will be applied to the installed plugins of component {}:\n{}\nDo you want to continue?",
                    component.to_string().log_color_highlight(),
                    rendered_steps.iter().map(|s| format!(" - {s}")).collect::<Vec<_>>().join("\n")
            ),
            None,
        )
    }

    pub fn confirm_deployment_installation_changes(
        &self,
        site: &str,
        rendered_steps: &[String],
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "The following changes will be applied to site {}:\n{}\nDo you want to continue?",
                site.to_string().log_color_highlight(),
                rendered_steps
                    .iter()
                    .map(|s| format!(" - {s}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            None,
        )
    }

    /// Interactive `profile new` wizard, used when no profile name was given. Without an
    /// interactive terminal the wizard cannot run, which is a usage error: the name (and the
    /// other options) must be passed as arguments.
    pub fn create_profile(&self) -> anyhow::Result<(ProfileName, Profile, bool)> {
        fn profile_name_required() -> HintError {
            HintError::ShowClapHelp {
                target: ShowClapHelpTarget::ProfileNew,
                error: "In non-interactive mode, NAME must be specified".to_string(),
            }
        }

        if self.ctx.yes() {
            self.confirm(
                true,
                "Do you want to create a new profile interactively?",
                None,
            )?;
        } else {
            match Confirm::new("Do you want to create a new profile interactively?")
                .with_help_message("If not, please specify the profile name as a command argument.")
                .with_default(true)
                .ask()
                .none_if_not_interactive()?
            {
                Some(true) => {}
                Some(false) => bail!(NonSuccessfulExit),
                None => bail!(profile_name_required()),
            }
        }

        let Some(profile_name) = Text::new("Profile Name: ")
            .with_validator(|value: &str| {
                if ProfileName::from(value).is_builtin() {
                    return Ok(Validation::Invalid(ErrorMessage::from(
                        "The requested profile name is a builtin one, please choose another name!",
                    )));
                }
                Ok(Validation::Valid)
            })
            .ask()
            .none_if_not_interactive()?
        else {
            bail!(profile_name_required());
        };

        let registry_service_url = CustomType::<Url>::new("Registry service URL:").ask()?;

        let worker_service_url = CustomType::<OptionalUrl>::new(
            "Worker service URL (empty to use component service url):",
        )
        .ask()?
        .0;

        let default_format =
            Select::new("Default output format:", Format::iter().collect::<Vec<_>>())
                .with_starting_cursor(2)
                .ask()?;

        let static_token =
            Password::new("Static token for authentication (leave empty for OAuth2):")
                .with_display_mode(PasswordDisplayMode::Masked)
                .without_confirmation()
                .with_help_message("Mainly for testing or custom servers")
                .ask()?;

        let auth = if static_token.is_empty() {
            AuthenticationConfig::empty_oauth2()
        } else {
            AuthenticationConfig::static_token(static_token)
        };

        let profile = Profile {
            custom_url: Some(registry_service_url),
            custom_worker_url: worker_service_url,
            allow_insecure: false,
            config: ProfileConfig { default_format },
            auth,
        };

        let set_as_active = Confirm::new("Set as active profile?")
            .with_default(false)
            .ask()?;

        Ok((profile_name.into(), profile, set_as_active))
    }

    /// Prompts (masked) for a required static authentication token, used when a
    /// profile is created with `--auth static` but no `--static-token`. In a
    /// non-interactive environment there is no way to ask, so it is reported as a
    /// usage error pointing at `--static-token`.
    pub fn prompt_static_token(&self) -> anyhow::Result<String> {
        let token = Password::new("Static authentication token:")
            .with_display_mode(PasswordDisplayMode::Masked)
            .without_confirmation()
            .with_help_message("Mainly for testing or custom servers")
            .with_validator(|value: &str| {
                if value.trim().is_empty() {
                    Ok(Validation::Invalid(ErrorMessage::from(
                        "A static token is required with --auth static",
                    )))
                } else {
                    Ok(Validation::Valid)
                }
            })
            .ask()
            .none_if_not_interactive()?;

        match token {
            Some(token) => Ok(token),
            None => bail!(HintError::ShowClapHelp {
                target: ShowClapHelpTarget::ProfileNew,
                error: "In non-interactive mode, --auth static requires --static-token <TOKEN>"
                    .to_string(),
            }),
        }
    }

    /// Prompts (masked) for a secret value when no value option was given. In a
    /// non-interactive environment it is reported as a usage error listing the
    /// value options of the target command.
    pub fn prompt_secret_value(
        &self,
        path: &str,
        target: ShowClapHelpTarget,
        value_options: &str,
    ) -> anyhow::Result<String> {
        let value = Password::new(&format!("Value of secret {path}:"))
            .with_display_mode(PasswordDisplayMode::Masked)
            .without_confirmation()
            .with_help_message(&format!("Or use one of {value_options}"))
            .with_validator(|value: &str| {
                if value.is_empty() {
                    Ok(Validation::Invalid(ErrorMessage::from(
                        "The value cannot be empty",
                    )))
                } else {
                    Ok(Validation::Valid)
                }
            })
            .ask()
            .none_if_not_interactive()?;

        match value {
            Some(value) => Ok(value),
            None => bail!(HintError::ShowClapHelp {
                target,
                error: format!("In non-interactive mode one of {value_options} is required"),
            }),
        }
    }

    pub fn select_repl_language(
        &self,
        repl_languages: Vec<ReplLanguage>,
    ) -> anyhow::Result<ReplLanguage> {
        Ok(Select::new("Select REPL language:", repl_languages).ask()?)
    }

    pub fn select_new_app_name(
        &self,
        placeholder: Option<&str>,
    ) -> anyhow::Result<Option<ApplicationName>> {
        let mut prompt = Text::new("Application name:");
        if let Some(placeholder) = placeholder {
            prompt = prompt.with_placeholder(placeholder);
        }

        let Some(app_name) = prompt
            .with_validator(|value: &str| {
                if let Err(error) = ApplicationName::from_str(value) {
                    return Ok(Validation::Invalid(ErrorMessage::Custom(error)));
                }
                Ok(Validation::Valid)
            })
            .ask()
            .none_if_not_interactive_logged()?
        else {
            return Ok(None);
        };

        Ok(Some(ApplicationName(app_name)))
    }

    pub fn select_new_app_path(&self) -> anyhow::Result<Option<PathBuf>> {
        let Some(location) = Select::new(
            "Where should the application be created?",
            vec![
                NewAppLocationOption::CurrentDirectory,
                NewAppLocationOption::NewDirectory,
            ],
        )
        .ask()
        .none_if_not_interactive_logged()?
        else {
            return Ok(None);
        };

        match location {
            NewAppLocationOption::CurrentDirectory => Ok(Some(PathBuf::from("."))),
            NewAppLocationOption::NewDirectory => {
                const NEW_APP_PATH_HINT: &str = "Use a relative path without '.' or '..' segments";

                let Some(path) = Text::new("Application directory path:")
                    .with_validator(|value: &str| {
                        let value = value.trim();

                        if value.is_empty() {
                            return Ok(Validation::Invalid(ErrorMessage::from(
                                "Please provide a directory path",
                            )));
                        }

                        let parsed = PathBuf::from(value);
                        if parsed.is_absolute() {
                            return Ok(Validation::Invalid(ErrorMessage::from(NEW_APP_PATH_HINT)));
                        }

                        let is_single_name = parsed
                            .components()
                            .all(|component| matches!(component, Component::Normal(_)));
                        if !is_single_name {
                            return Ok(Validation::Invalid(ErrorMessage::from(NEW_APP_PATH_HINT)));
                        }

                        Ok(Validation::Valid)
                    })
                    .ask()
                    .none_if_not_interactive_logged()?
                else {
                    return Ok(None);
                };

                Ok(Some(PathBuf::from(path)))
            }
        }
    }

    pub fn select_new_app_templates_ts(&self) -> anyhow::Result<Option<Vec<AppTemplateName>>> {
        let app_template_repo = self.ctx.app_template_repo()?;

        let available_languages = app_template_repo
            .languages()
            .iter()
            .copied()
            .sorted()
            .collect::<Vec<_>>();

        let Some(language) = Select::new("Select languages:", available_languages)
            .ask()
            .none_if_not_interactive_logged()?
        else {
            return Ok(None);
        };

        let template_options = app_template_repo
            .agent_templates(language)?
            .values()
            .map(|template| TemplateOption {
                template_name: template.0.name.clone(),
                description: template.0.description().to_string(),
            })
            .collect::<Vec<_>>();

        loop {
            let Some(selected) = MultiSelect::new("Select templates:", template_options.clone())
                .with_help_message("Use Space to select templates, then Enter to confirm")
                .ask()
                .none_if_not_interactive_logged()?
            else {
                return Ok(None);
            };

            if selected.is_empty() {
                log_warn("Please select at least one template using Space before pressing Enter");
                logln("");
                continue;
            }

            return Ok(Some(
                selected
                    .into_iter()
                    .map(|template| template.template_name)
                    .collect(),
            ));
        }
    }

    pub fn select_component_for_template(
        &self,
        template_name: &AppTemplateName,
        component_names: Vec<ComponentName>,
    ) -> anyhow::Result<Option<ComponentName>> {
        let prompt = format!("Select component for template {}:", template_name.as_str());

        Select::new(&prompt, component_names)
            .ask()
            .none_if_not_interactive_logged()
    }

    pub fn confirm_multi_component_layout_upgrade(
        &self,
        component_name: &ComponentName,
    ) -> anyhow::Result<bool> {
        self.confirm(
            true,
            format!(
                "The above multi-component layout upgrade steps for component {} will now be applied. Do you want to continue?",
                component_name.as_str().log_color_highlight(),
            ),
            None,
        )
    }

    pub fn confirm_template_plan_apply(&self) -> anyhow::Result<bool> {
        self.confirm(
            true,
            "The above template plan steps will now be applied. Do you want to continue?",
            None,
        )
    }

    pub fn confirm_dependency_fix_plan_apply(&self) -> anyhow::Result<bool> {
        self.confirm(
            true,
            "The above dependency and configuration update steps will now be applied. Do you want to continue?",
            None,
        )
    }

    pub fn confirm_tool_grant_plan_apply(&self) -> anyhow::Result<bool> {
        self.confirm(
            true,
            "The environment tool grant changes above are a separate setup step required before remote tool metadata can be read and the build or deployment plan can continue. They are committed immediately and are not rolled back if the build fails or the deployment is later cancelled. Do you want to apply them?",
            None,
        )
    }

    pub fn confirm_new_app_in_non_empty_dir(&self, path: &Path) -> anyhow::Result<bool> {
        self.confirm(
            false,
            format!(
                "Target directory {} is not empty. Do you want to continue creating a new application there?",
                path.log_color_highlight()
            ),
            Some("Choose a new empty directory to skip this confirmation."),
        )
    }

    fn confirm<M: AsRef<str>>(
        &self,
        default: bool,
        message: M,
        extra_hint: Option<&str>,
    ) -> anyhow::Result<bool> {
        confirm(self.ctx.yes(), default, message, extra_hint)
    }
}

#[derive(Debug, Clone)]
struct OptionalUrl(Option<Url>);

impl Display for OptionalUrl {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            None => Ok(()),
            Some(url) => write!(f, "{url}"),
        }
    }
}

impl FromStr for OptionalUrl {
    type Err = url::ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            Ok(OptionalUrl(None))
        } else {
            Ok(OptionalUrl(Some(Url::from_str(s)?)))
        }
    }
}

trait InquireResultExtensions<T> {
    fn none_if_not_interactive(self) -> anyhow::Result<Option<T>>;

    fn none_if_not_interactive_logged(self) -> anyhow::Result<Option<T>>
    where
        Self: Sized,
    {
        self.none_if_not_interactive().inspect(|value| {
            if value.is_none() {
                logln("");
                log_warn("Detected non-interactive environment, stopping interactive wizard");
                logln("");
            }
        })
    }
}

impl<T> InquireResultExtensions<T> for InquireResult<T> {
    fn none_if_not_interactive(self) -> anyhow::Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(err) if is_interactive_not_available_inquire_error(&err) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
}

fn is_interactive_not_available_inquire_error(err: &InquireError) -> bool {
    match err {
        InquireError::NotTTY => true,
        InquireError::InvalidConfiguration(_) => false,
        InquireError::IO(_) => {
            // NOTE: we consider IO errors as "not interactive" in general, e.g. currently this case
            //       triggers if stdin is not available
            true
        }
        InquireError::OperationCanceled => false,
        InquireError::OperationInterrupted => false,
        InquireError::Custom(_) => false,
    }
}

static PROMPTS_REFUSED: AtomicBool = AtomicBool::new(false);

/// Makes every question that the CLI would ask its user fail at once with [`InputRequired`],
/// for a process that has no user at a terminal and whose stdin carries a protocol, such as
/// `golem mcp serve`. It covers the prompts asked through [`Ask`], the confirmations, and the
/// reads of [`stdin`] and [`async_stdin`].
pub fn refuse_prompts() {
    PROMPTS_REFUSED.store(true, Ordering::Relaxed);
}

pub fn prompts_refused() -> bool {
    PROMPTS_REFUSED.load(Ordering::Relaxed)
}

/// The only way to ask the user with an `inquire` prompt: `ask` asks, unless the process
/// refuses prompts, when it fails at once with an [`InquireError::Custom`] that holds the
/// [`InputRequired`] of the question. Clippy refuses a direct `prompt` call in this crate.
pub trait Ask: Sized {
    type Output;

    fn kind(&self) -> PromptKind;
    fn message(&self) -> &str;
    fn options(&self) -> Vec<String> {
        vec![]
    }
    fn prompt_now(self) -> InquireResult<Self::Output>;

    fn ask(self) -> InquireResult<Self::Output> {
        self.ask_answered_by(None)
    }

    /// Asks a question that `answer` answers in advance.
    fn ask_answered_by(self, answer: Option<PromptAnswer>) -> InquireResult<Self::Output> {
        if prompts_refused() {
            return Err(InquireError::Custom(Box::new(InputRequired {
                kind: self.kind(),
                question: message_for_output(self.message()),
                options: self.options(),
                answer,
            })));
        }
        self.prompt_now()
    }
}

impl Ask for Confirm<'_> {
    type Output = bool;

    fn kind(&self) -> PromptKind {
        PromptKind::Confirm
    }

    fn message(&self) -> &str {
        self.message
    }

    #[allow(clippy::disallowed_methods)]
    fn prompt_now(self) -> InquireResult<bool> {
        self.prompt()
    }
}

impl Ask for Text<'_, '_> {
    type Output = String;

    fn kind(&self) -> PromptKind {
        PromptKind::Text
    }

    fn message(&self) -> &str {
        self.message
    }

    #[allow(clippy::disallowed_methods)]
    fn prompt_now(self) -> InquireResult<String> {
        self.prompt()
    }
}

impl Ask for Password<'_> {
    type Output = String;

    fn kind(&self) -> PromptKind {
        PromptKind::Password
    }

    fn message(&self) -> &str {
        self.message
    }

    #[allow(clippy::disallowed_methods)]
    fn prompt_now(self) -> InquireResult<String> {
        self.prompt()
    }
}

impl<T: Clone> Ask for CustomType<'_, T> {
    type Output = T;

    fn kind(&self) -> PromptKind {
        PromptKind::Text
    }

    fn message(&self) -> &str {
        self.message
    }

    #[allow(clippy::disallowed_methods)]
    fn prompt_now(self) -> InquireResult<T> {
        self.prompt()
    }
}

impl<T: Display> Ask for Select<'_, T> {
    type Output = T;

    fn kind(&self) -> PromptKind {
        PromptKind::Select
    }

    fn message(&self) -> &str {
        self.message
    }

    fn options(&self) -> Vec<String> {
        self.options
            .iter()
            .map(|option| message_for_output(option.to_string()))
            .collect()
    }

    #[allow(clippy::disallowed_methods)]
    fn prompt_now(self) -> InquireResult<T> {
        self.prompt()
    }
}

impl<T: Display> Ask for MultiSelect<'_, T> {
    type Output = Vec<T>;

    fn kind(&self) -> PromptKind {
        PromptKind::MultiSelect
    }

    fn message(&self) -> &str {
        self.message
    }

    fn options(&self) -> Vec<String> {
        self.options
            .iter()
            .map(|option| message_for_output(option.to_string()))
            .collect()
    }

    #[allow(clippy::disallowed_methods)]
    fn prompt_now(self) -> InquireResult<Vec<T>> {
        self.prompt()
    }
}

fn stdin_refused(reads: &str) -> anyhow::Error {
    anyhow::Error::new(InputRequired {
        kind: PromptKind::Stdin,
        question: reads.to_string(),
        options: vec![],
        answer: None,
    })
}

/// The process's stdin, for a command that reads `reads` from it. It fails at once with
/// [`InputRequired`] when the process refuses prompts, because stdin then carries a protocol.
/// Clippy refuses `std::io::stdin` elsewhere in this crate.
#[allow(clippy::disallowed_methods)]
pub fn stdin(reads: &str) -> anyhow::Result<std::io::Stdin> {
    if prompts_refused() {
        return Err(stdin_refused(reads));
    }
    Ok(std::io::stdin())
}

/// The process's stdin for async reads, as [`stdin`].
#[allow(clippy::disallowed_methods)]
pub fn async_stdin(reads: &str) -> anyhow::Result<tokio::io::Stdin> {
    if prompts_refused() {
        return Err(stdin_refused(reads));
    }
    Ok(tokio::io::stdin())
}

/// Whether stdin is a terminal. It reads nothing.
#[allow(clippy::disallowed_methods)]
pub fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

fn confirm<M: AsRef<str>>(
    yes: bool,
    default: bool,
    message: M,
    extra_hint: Option<&str>,
) -> anyhow::Result<bool> {
    const YES_FLAG_HINT: &str = "To automatically confirm such questions use the '--yes' flag.";

    logln("");

    if yes {
        log_warn_action("Auto confirming", "");
        for line in message.as_ref().cyan().lines() {
            logln(format!("> {line}"));
        }
        return Ok(true);
    }

    if prompts_refused() {
        bail!(InputRequired {
            kind: PromptKind::Confirm,
            question: message_for_output(message.as_ref()),
            options: vec![],
            answer: Some(PromptAnswer::Yes),
        });
    }

    let hint = match extra_hint {
        Some(extra_hint) => format!("{YES_FLAG_HINT} {extra_hint}"),
        None => YES_FLAG_HINT.to_string(),
    };

    let result = match Confirm::new(message.as_ref())
        .with_help_message(&hint)
        .with_default(default)
        .ask()
    {
        Ok(result) => Ok(result),
        Err(error) => {
            if is_interactive_not_available_inquire_error(&error) {
                logln("\n\n");
                log_error(
                    "This action requires confirmation, but the current shell is non-interactive.",
                );
                log_error(
                    "Re-run the same command with the '--yes' (or '-Y') flag to auto-confirm.",
                );
                Ok(false)
            } else {
                Err(error.into())
            }
        }
    };

    logln("");

    result
}

#[derive(Clone)]
struct TemplateOption {
    pub template_name: AppTemplateName,
    pub description: String,
}

#[derive(Clone)]
enum NewAppLocationOption {
    CurrentDirectory,
    NewDirectory,
}

impl Display for NewAppLocationOption {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            NewAppLocationOption::CurrentDirectory => {
                write!(f, "Use current directory (.)")
            }
            NewAppLocationOption::NewDirectory => write!(f, "Use a new directory"),
        }
    }
}

impl Display for TemplateOption {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {}",
            self.template_name.as_str().log_color_highlight(),
            self.description
        )
    }
}

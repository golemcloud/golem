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

use crate::command::environment::EnvironmentSubcommand;
use crate::command_handler::Handlers;
use crate::context::Context;
use crate::error::HintError;
use crate::error::HintError::NoApplicationManifestFound;
use crate::error::NonSuccessfulExit;
use crate::error::OutsideEnvironment;
use crate::error::service::MapServiceError;
use crate::log::{
    LogColorize, LogIndent, log_action, log_error, log_skipping_up_to_date, log_warn_action, logln,
};
use crate::model::deploy::log_unified_diff;
use crate::model::environment::{EnvironmentListView, EnvironmentSyncDeploymentOptionsResult};
use crate::model::environment::{
    EnvironmentReference, EnvironmentResolveMode, ResolvedEnvironmentIdentity,
};
use crate::model::help::EnvironmentNameHelp;
use crate::model::plugin::PluginGrantKey;
use crate::model::text_format::log_text_view;
use anyhow::{anyhow, bail};
use golem_client::api::{EnvironmentClient, MeClient};
use golem_client::model::{EnvironmentCreation, EnvironmentPluginGrantWithDetails};
use golem_common::cache::SimpleCache;
use golem_common::model::application::ApplicationId;
use golem_common::model::diff;
use golem_common::model::diff::Diffable;
use golem_common::model::environment::{EnvironmentName, EnvironmentUpdate};
use std::collections::HashMap;
use std::sync::Arc;

pub struct EnvironmentCommandHandler {
    ctx: Arc<Context>,
}

impl EnvironmentCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn handle_command(&self, subcommand: EnvironmentSubcommand) -> anyhow::Result<()> {
        match subcommand {
            EnvironmentSubcommand::SyncDeploymentOptions => {
                self.cmd_sync_deployment_options().await
            }

            EnvironmentSubcommand::List => self.cmd_list().await,
        }
    }

    async fn cmd_sync_deployment_options(&self) -> anyhow::Result<()> {
        let environment = self
            .resolve_environment(EnvironmentResolveMode::ManifestOnly)
            .await?;

        let updated = self
            .ensure_environment_deployment_options(&environment)
            .await?;
        if !updated {
            log_skipping_up_to_date("updating environment deployment options");
        }

        self.ctx
            .log_handler()
            .log_output(EnvironmentSyncDeploymentOptionsResult { updated })?;

        Ok(())
    }

    async fn cmd_list(&self) -> anyhow::Result<()> {
        let env_summaries = self.list_visible_environment_details().await?;

        if env_summaries.is_empty() && !self.ctx.format().is_structured() {
            logln(format!(
                "No application environments are available. Use '{}' to create one.",
                "golem deploy".log_color_highlight()
            ));
            return Ok(());
        }

        self.ctx.log_handler().log_output(EnvironmentListView {
            environments: env_summaries,
        })?;

        Ok(())
    }

    pub async fn list_visible_environment_details(
        &self,
    ) -> anyhow::Result<Vec<golem_client::model::EnvironmentWithDetails>> {
        Ok(self
            .ctx
            .golem_clients()
            .await?
            .me
            .list_visible_environments(None, None, None)
            .await
            .map_service_error()?
            .values)
    }

    pub async fn resolve_environment(
        &self,
        mode: EnvironmentResolveMode,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        if let Some(pinned) = self.ctx.pinned_environment() {
            if let Some(environment_reference) = self.ctx.environment_reference()
                && !mode.allowed(environment_reference)
            {
                self.environment_is_required_error(mode)?;
            }
            return self.current_pinned_environment(pinned).await;
        }

        let resolved = match self.ctx.environment_reference() {
            Some(environment_reference) => {
                self.resolve_environment_reference(mode, environment_reference)
                    .await
            }
            None => self.resolve_manifest_environment(mode).await,
        }?;

        self.ensure_diff_model_version_compatible(resolved)
    }

    fn ensure_diff_model_version_compatible(
        &self,
        resolved: ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        let expected_cli_diff_model_version = diff::DIFF_MODEL_VERSION;
        let server_diff_model_version = resolved.server_environment.diff_model_version;

        if server_diff_model_version != expected_cli_diff_model_version {
            bail!(HintError::DiffModelVersionMismatch {
                expected_cli_diff_model_version,
                server_diff_model_version,
            });
        }

        Ok(resolved)
    }

    async fn resolve_manifest_environment(
        &self,
        mode: EnvironmentResolveMode,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        match self.ctx.manifest_environment() {
            Some(env) => match &env.environment.account {
                Some(account) => {
                    let visible_environment = self
                        .ctx
                        .golem_clients()
                        .await?
                        .me
                        .list_visible_environments(
                            Some(account),
                            Some(&env.application_name.0),
                            Some(&env.environment_name.0),
                        )
                        .await
                        .map_service_error()?
                        .values
                        .pop();

                    if let Some(visible_environment) = visible_environment {
                        return Ok(ResolvedEnvironmentIdentity::from_summary(
                            None,
                            visible_environment,
                        ));
                    }

                    let account = self
                        .ctx
                        .account_handler()
                        .select_account_or_err(
                            crate::command::shared_args::AccountScopeOptionalArgs {
                                account: Some(account.clone()),
                                account_id: None,
                            },
                        )
                        .await?;
                    let application = self
                        .ctx
                        .app_handler()
                        .get_or_create_server_application(&account.id, &env.application_name)
                        .await?;
                    let environment = self
                        .get_or_create_server_environment_by_manifest(
                            &application.id,
                            &env.environment_name,
                        )
                        .await?;
                    Ok(ResolvedEnvironmentIdentity::from_app_and_env(
                        None,
                        application,
                        environment,
                    ))
                }
                None => {
                    let application = self
                        .ctx
                        .app_handler()
                        .get_or_create_server_application_by_manifest()
                        .await?;

                    match application {
                        Some(application) => {
                            let environment = self
                                .get_or_create_server_environment_by_manifest(
                                    &application.id,
                                    &env.environment_name,
                                )
                                .await?;
                            Ok(ResolvedEnvironmentIdentity::from_app_and_env(
                                None,
                                application,
                                environment,
                            ))
                        }
                        None => self.environment_is_required_error(mode),
                    }
                }
            },
            None => self.environment_is_required_error(mode),
        }
    }

    async fn resolve_environment_reference(
        &self,
        mode: EnvironmentResolveMode,
        environment_reference: &EnvironmentReference,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        if !mode.allowed(environment_reference) {
            self.environment_is_required_error(mode)?;
        }

        match environment_reference {
            // NOTE: when only the env name is included in the reference
            //       we expect it to be a manifest environment.
            //       If such an environment exists in the manifest, then it is already selected
            //       during context init
            EnvironmentReference::Environment {
                environment_name: _,
            } => self.resolve_manifest_environment(mode).await,
            // NOTE: with app-env references we DO NOT create anything, these are used for
            //       querying without using the manifest
            EnvironmentReference::ApplicationEnvironment {
                application_name,
                environment_name,
            } => {
                let application = self
                    .ctx
                    .app_handler()
                    .get_server_application_or_err(&self.ctx.account_id().await?, application_name)
                    .await?;

                let environment = self
                    .get_server_environment_or_err(&application.id, environment_name)
                    .await?;
                Ok(ResolvedEnvironmentIdentity::from_app_and_env(
                    Some(environment_reference),
                    application,
                    environment,
                ))
            }
            EnvironmentReference::AccountApplicationEnvironment {
                account_email,
                application_name,
                environment_name,
            } => {
                let env_summary = self
                    .ctx
                    .golem_clients()
                    .await?
                    .me
                    .list_visible_environments(
                        Some(account_email),
                        Some(&application_name.0),
                        Some(&environment_name.0),
                    )
                    .await
                    .map_service_error()?
                    .values
                    .pop();

                match env_summary {
                    Some(env_summary) => Ok(ResolvedEnvironmentIdentity::from_summary(
                        Some(environment_reference),
                        env_summary,
                    )),
                    None => {
                        log_error(format!(
                            "Environment {} not found",
                            environment_reference.to_string().log_color_highlight()
                        ));

                        self.show_available_application_environments().await?;

                        bail!(NonSuccessfulExit);
                    }
                }
            }
        }
    }

    pub async fn resolve_opt_environment_reference(
        &self,
        mode: EnvironmentResolveMode,
        environment_reference: Option<&EnvironmentReference>,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        match &environment_reference {
            Some(environment_reference) => match self.ctx.pinned_environment() {
                Some(pinned) => {
                    self.resolve_environment_reference_in_pinned(
                        mode,
                        environment_reference,
                        pinned,
                    )
                    .await
                }
                None => {
                    self.ctx
                        .environment_handler()
                        .resolve_environment_reference(mode, environment_reference)
                        .await
                }
            },
            None => {
                self.ctx
                    .environment_handler()
                    .resolve_environment(mode)
                    .await
            }
        }
    }

    pub async fn resolve_opt_environment_reference_read_only(
        &self,
        mode: EnvironmentResolveMode,
        environment_reference: Option<&EnvironmentReference>,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        let environment_reference = environment_reference.or(self.ctx.environment_reference());
        let resolved = match environment_reference {
            Some(environment_reference @ EnvironmentReference::ApplicationEnvironment { .. })
            | Some(
                environment_reference @ EnvironmentReference::AccountApplicationEnvironment {
                    ..
                },
            ) => {
                self.resolve_environment_reference(mode, environment_reference)
                    .await?
            }
            Some(EnvironmentReference::Environment { .. }) | None => {
                if let Some(environment_reference) = environment_reference
                    && !mode.allowed(environment_reference)
                {
                    return self.environment_is_required_error(mode);
                }
                let manifest_environment = self
                    .ctx
                    .selected_manifest_environment()
                    .ok_or(HintError::NoApplicationManifestFound)?;
                let summary = self
                    .ctx
                    .golem_clients()
                    .await?
                    .me
                    .list_visible_environments(
                        manifest_environment.environment.account.as_deref(),
                        Some(&manifest_environment.application_name.0),
                        Some(&manifest_environment.environment_name.0),
                    )
                    .await
                    .map_service_error()?
                    .values
                    .into_iter()
                    .find(|summary| {
                        summary.application.name == manifest_environment.application_name
                            && summary.environment.name == manifest_environment.environment_name
                    })
                    .ok_or_else(|| {
                        anyhow!(
                            "Environment {}/{} is not visible",
                            manifest_environment.application_name.0,
                            manifest_environment.environment_name.0
                        )
                    })?;
                ResolvedEnvironmentIdentity::from_summary(environment_reference, summary)
            }
        };

        self.ensure_diff_model_version_compatible(resolved)
    }

    /// Resolves a reference that a command argument names, such as the environment of a qualified
    /// agent ID, and refuses it unless it is the pinned environment under its current names. A
    /// reference whose names differ is refused; one whose names match is resolved and compared by
    /// ID, because the same names can belong to another account.
    async fn resolve_environment_reference_in_pinned(
        &self,
        mode: EnvironmentResolveMode,
        environment_reference: &EnvironmentReference,
        pinned: &ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        let current = self.current_pinned_environment(pinned).await?;
        let outside = || OutsideEnvironment {
            requested: environment_reference.to_string(),
            environment: format!(
                "{}/{}",
                current.application_name.0, current.environment_name.0
            ),
        };
        let (application_name, environment_name) = match environment_reference {
            EnvironmentReference::Environment { environment_name } => {
                if *environment_name != current.environment_name {
                    bail!(outside());
                }
                if !mode.allowed(environment_reference) {
                    self.environment_is_required_error(mode)?;
                }
                return Ok(current);
            }
            EnvironmentReference::ApplicationEnvironment {
                application_name,
                environment_name,
            }
            | EnvironmentReference::AccountApplicationEnvironment {
                application_name,
                environment_name,
                ..
            } => (application_name, environment_name),
        };
        if *application_name != current.application_name
            || *environment_name != current.environment_name
        {
            bail!(outside());
        }
        let resolved = self
            .resolve_environment_reference(mode, environment_reference)
            .await?;
        if resolved.environment_id != current.environment_id {
            bail!(outside());
        }
        Ok(current)
    }

    /// The pinned environment as the server has it now: with its current names and its current
    /// deployment. The pin is the environment's ID, so a renamed environment is still the same
    /// one, and a deleted one fails with the server's not-found error.
    async fn current_pinned_environment(
        &self,
        pinned: &ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<ResolvedEnvironmentIdentity> {
        let server_environment = self
            .ctx
            .golem_clients()
            .await?
            .environment
            .get_environment(&pinned.environment_id.0)
            .await
            .map_service_error()?;
        self.ensure_diff_model_version_compatible(ResolvedEnvironmentIdentity {
            application_name: server_environment.application_name.clone(),
            environment_name: server_environment.name.clone(),
            server_environment,
            ..pinned.clone()
        })
    }

    async fn get_server_environment(
        &self,
        application_id: &ApplicationId,
        environment_name: &EnvironmentName,
    ) -> anyhow::Result<Option<golem_client::model::Environment>> {
        Ok(self
            .ctx
            .golem_clients()
            .await?
            .environment
            .get_application_environment(&application_id.0, &environment_name.0)
            .await
            .map_service_error_not_found_as_opt()?)
    }

    async fn get_server_environment_or_err(
        &self,
        application_id: &ApplicationId,
        environment_name: &EnvironmentName,
    ) -> anyhow::Result<golem_client::model::Environment> {
        match self
            .get_server_environment(application_id, environment_name)
            .await?
        {
            Some(environment) => Ok(environment),
            None => {
                log_error(format!(
                    "Environment {} not found",
                    environment_name.0.log_color_highlight()
                ));

                self.show_available_application_environments().await?;

                bail!(NonSuccessfulExit);
            }
        }
    }

    async fn get_or_create_server_environment_by_manifest(
        &self,
        application_id: &ApplicationId,
        environment_name: &EnvironmentName,
    ) -> anyhow::Result<golem_client::model::Environment> {
        match self
            .get_server_environment(application_id, environment_name)
            .await?
        {
            Some(environment) => Ok(environment),
            None => {
                let Some(deployment_options) = self.ctx.manifest_environment_deployment_options()
                else {
                    bail!(NoApplicationManifestFound)
                };

                Ok(self
                    .ctx
                    .golem_clients()
                    .await?
                    .environment
                    .create_environment(
                        &application_id.0,
                        &EnvironmentCreation {
                            name: environment_name.clone(),
                            compatibility_check: deployment_options.compatibility_check(),
                            tool_compatibility_mode: deployment_options.tool_compatibility_mode(),
                            version_check: deployment_options.version_check(),
                            security_overrides: deployment_options.security_overrides(),
                        },
                    )
                    .await
                    .map_service_error()?)
            }
        }
    }

    // Returns true if the deployment options have been updated
    pub async fn ensure_environment_deployment_options(
        &self,
        environment: &ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<bool> {
        let Some(manifest_options) = self.ctx.manifest_environment_deployment_options() else {
            bail!(NoApplicationManifestFound)
        };

        let diffable_manifest_options = manifest_options.to_diffable();
        let diffable_current_options = environment.server_environment.to_diffable();

        let Some(_diff) = diffable_manifest_options.diff_with_current(&diffable_current_options)?
        else {
            return Ok(false);
        };

        let unified_diff = diffable_manifest_options.unified_yaml_diff_with_current(
            &diffable_current_options,
            diff::SerializeMode::ValueIfAvailable,
        )?;

        log_warn_action("Detected", "environment deployment option changes");
        {
            let _indent = self.ctx.log_handler().decorated_indent_secondary();
            log_unified_diff(&unified_diff);
        }
        let _indent = LogIndent::new();

        if !self
            .ctx
            .interactive_handler()
            .confirm_environment_deployment_options()?
        {
            bail!(NonSuccessfulExit);
        };

        {
            log_warn_action("Updating", "environment deployment options");
            self.ctx
                .golem_clients()
                .await?
                .environment
                .update_environment(
                    &environment.environment_id.0,
                    &EnvironmentUpdate {
                        name: None,
                        current_revision: environment.server_environment.revision,
                        compatibility_check: Some(manifest_options.compatibility_check()),
                        tool_compatibility_mode: Some(manifest_options.tool_compatibility_mode()),
                        version_check: Some(manifest_options.version_check()),
                        security_overrides: Some(manifest_options.security_overrides()),
                    },
                )
                .await
                .map_service_error()?;
            log_action("Updated", "")
        }

        Ok(true)
    }

    fn environment_is_required_error<T>(&self, mode: EnvironmentResolveMode) -> anyhow::Result<T> {
        match mode {
            EnvironmentResolveMode::ManifestOnly => {
                log_error(
                    "The requested command requires an environment defined in an application manifest.",
                );
            }
            EnvironmentResolveMode::Any => {
                log_error(
                    "The requested command requires an environment from an application manifest or via flags or environment variables.",
                );
            }
        }
        logln("");
        log_text_view(&EnvironmentNameHelp);
        bail!(NonSuccessfulExit);
    }

    pub async fn show_available_application_environments(&self) -> anyhow::Result<()> {
        let _indent = LogIndent::stash();

        logln("");

        let env_summaries = self
            .ctx
            .golem_clients()
            .await?
            .me
            .list_visible_environments(None, None, None)
            .await
            .map_service_error()?
            .values;

        if env_summaries.is_empty() {
            logln(format!(
                "No application environments are available. Use '{}' to create one.",
                "golem deploy".log_color_highlight()
            ));
        } else {
            logln(
                "Available application environments:"
                    .log_color_help_group()
                    .to_string(),
            );
            logln("");
            log_text_view(&EnvironmentListView {
                environments: env_summaries,
            });
        }

        Ok(())
    }

    pub async fn plugin_grants(
        &self,
        environment: &ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>> {
        self.ctx
            .caches()
            .plugin_grants
            .get_or_insert_simple(&environment.environment_id, {
                let ctx = self.ctx.clone();
                async move || {
                    ctx.golem_clients()
                        .await?
                        .environment
                        .list_environment_environment_plugin_grants(&environment.environment_id.0)
                        .await
                        .map_service_error()
                        .map_err(|err| Arc::new(err.into()))
                        .map(|result| {
                            {
                                result.values.into_iter().map(|p| {
                                    (
                                        PluginGrantKey {
                                            account: p.plugin_account.email.to_string(),
                                            name: p.plugin.name.clone(),
                                            version: p.plugin.version.clone(),
                                        },
                                        p,
                                    )
                                })
                            }
                            .collect()
                        })
                }
            })
            .await
            .map_err(|err| anyhow!(err))
    }
}

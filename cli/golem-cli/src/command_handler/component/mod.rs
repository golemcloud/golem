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
use crate::app::context::{BuildContext, validated_to_anyhow};

use crate::command::component::ComponentSubcommand;
use crate::command::shared_args::{OptionalComponentNames, PostDeployArgs};
use crate::command_handler::Handlers;
use crate::command_handler::component::ifs::IfsFileManager;
use crate::command_handler::component::staging::ComponentStager;
use crate::context::Context;
use crate::error::NonSuccessfulExit;
use crate::error::service::MapServiceError;
use crate::local_observability::LocalObservabilityClient;
use crate::log::{LogColorize, LogIndent, log_action, log_error, log_warn_action, logln};
use crate::model::agent::action_result::{
    AgentDeleteAllView, AgentDeletionMeta, AgentRedeployResult, AgentRedeploymentMeta,
};
use crate::model::agent::{AgentActionError, AgentUpdateMode};
use crate::model::app::{
    ApplicationComponentSelectMode, BuildConfig, ComponentDependency, DynamicHelpSections,
};
use crate::model::app_raw;
use crate::model::cascade::property::Property;
use crate::model::cascade::property::tool_bindings::ToolBindingState;
use crate::model::component::{
    AgentTypeManifestProvisionConfig, ComponentDeployProperties, ComponentNameMatchKind,
    ComponentRevisionSelection, ComponentView, PendingRemoteInitialFile, RemoteToolDeploymentPlan,
    ResolvedManifestComponentsAndTools, SelectedComponents, ToolManifestDeploymentConfig,
    ToolManifestProvisionConfig, agent_type_reads_identity_from_env,
    component_initial_permission_recipient_context, initial_permission_from_manifest_card,
    initial_permission_recipient_context, own_env_var_read_grant,
    unreadable_agent_identity_env_vars,
};
use crate::model::component::{ComponentGetView, ComponentListView, ComponentManifestTraceView};
use crate::model::config::{collect_unused_leaf_paths, value_at_path};
use crate::model::deploy::{
    DeployConfig, TryUpdateAllWorkersView, UpdateStagedComponentError, UpdateStagedComponentResult,
};
use crate::model::environment::{
    EnvironmentReference, EnvironmentResolveMode, ResolvedEnvironmentIdentity,
};
use crate::model::help::ComponentNameHelp;
use crate::model::language::GuestLanguage;
use crate::model::local_observability::{LocalObservabilityCapability, LocalObservabilityStatus};
use crate::model::plugin::PluginGrantKey;
use crate::model::text_format::log_text_view;
use crate::model::tool_deployment::{
    DiscoveredToolImplementation, ToolEntityPath, ToolImplementationSource, ToolValidationCode,
    ToolValidationIssue, ToolValidationPhase, add_tool_issues,
};
use crate::model::tool_release::ResolvedToolGrants;
use crate::validation::ValidationBuilder;
use anyhow::{Context as AnyhowContext, anyhow, bail};
use futures_util::future::OptionFuture;
use golem_client::api::ComponentClient;
use golem_client::model::{ComponentCreation, ComponentDto};
use golem_common::cache::SimpleCache;
use golem_common::model::account::AccountEmail;
use golem_common::model::agent::AgentFileContentHash;
use golem_common::model::agent::{AgentConfigSource, AgentTypeName};
use golem_common::model::agent_config::CanonicalAgentConfigPath;
use golem_common::model::agent_secret::CanonicalAgentSecretPath;
use golem_common::model::application::ApplicationName;
use golem_common::model::component::{
    AgentConfigEntryDto, AgentFilePath, ComponentId, ComponentName, ComponentRevision,
    ComponentUpdate, InitialAgentFile, InstalledPlugin, PluginPriority,
};
use golem_common::model::deployment::DeploymentPlanComponentEntry;
use golem_common::model::diff;
use golem_common::model::environment::EnvironmentName;
use golem_common::model::environment_plugin_grant::EnvironmentPluginGrantWithDetails;
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::plugin_registration::PluginSpecDto;
use golem_common::model::tool::{
    RemoteToolDeployment, SecretKeyScope, ToolBindingInput, ToolName, ToolProvisionConfig,
};
use golem_common::model::tool_middleware::{RemoteToolMiddlewareDeployment, ToolMiddlewareName};
use golem_common::model::tool_middleware_release::ToolMiddlewareReleaseReference;
use golem_common::model::tool_release::{ToolReleaseById, ToolReleaseReference};
use golem_common::schema::agent::AgentTypeSchema;
use golem_common::schema::tool::Tool;
use golem_common::schema::tool::validation::{validate_tool, validate_tool_middleware};
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

pub mod ifs;
mod staging;

pub struct ComponentCommandHandler {
    ctx: Arc<Context>,
}

impl ComponentCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub fn handle_command(
        &self,
        subcommand: ComponentSubcommand,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + '_>> {
        Box::pin(async move {
            match subcommand {
                ComponentSubcommand::List => self.cmd_list().await,
                ComponentSubcommand::Get {
                    component_name,
                    revision,
                } => self.cmd_get(component_name.component_name, revision).await,

                ComponentSubcommand::UpdateAgents {
                    component_name,
                    update_mode,
                    r#await,
                    disable_wakeup,
                } => {
                    self.cmd_update_agents(
                        component_name.component_name,
                        update_mode,
                        r#await,
                        disable_wakeup,
                    )
                    .await
                }
                ComponentSubcommand::RedeployAgents { component_name } => {
                    self.cmd_redeploy_agents(component_name.component_name)
                        .await
                }
                ComponentSubcommand::ManifestTrace {
                    component_name,
                    build,
                } => self.cmd_manifest_trace(component_name, build).await,
            }
        })
    }

    async fn cmd_list(&self) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;

        let components = environment
            .with_current_deployment_revision_or_default_warn(
                |current_deployment_revision| async move {
                    Ok(self
                        .ctx
                        .golem_clients()
                        .await?
                        .component
                        .list_deployment_components(
                            &environment.environment_id.0,
                            current_deployment_revision.into(),
                        )
                        .await?
                        .values
                        .into_iter()
                        .map(ComponentView::new)
                        .collect::<Vec<_>>())
                },
            )
            .await?;

        self.ctx
            .log_handler()
            .log_output(ComponentListView { components })?;

        Ok(())
    }

    async fn cmd_get(
        &self,
        component_name: Option<ComponentName>,
        revision: Option<ComponentRevision>,
    ) -> anyhow::Result<()> {
        let selected_components = self
            .must_select_components_by_app_dir_or_name(component_name.as_ref())
            .await?;

        if revision.is_some() && selected_components.component_names.len() > 1 {
            log_error("Version cannot be specified when multiple components are selected!");
            logln("");
            logln(format!(
                "Selected components: {}",
                selected_components
                    .component_names
                    .iter()
                    .map(|cn| cn.0.log_color_highlight())
                    .join(", ")
            ));
            logln("");
            logln(
                "Specify the requested component name or switch to an application directory with exactly one component!",
            );
            logln("");
            bail!(NonSuccessfulExit);
        }

        let mut component_views = Vec::<ComponentView>::new();

        for component_name in &selected_components.component_names {
            let component = self
                .resolve_component(
                    &selected_components.environment,
                    component_name,
                    revision.map(|revision| revision.into()),
                )
                .await?;
            if let Some(component) = component {
                component_views.push(ComponentView::new(component));
            }
        }

        if component_views.is_empty() && component_name.is_some() {
            // Retry selection (this time with not allowing "not founds")
            // so we get error messages for app component names.
            self.ctx
                .app_handler()
                .opt_select_components(
                    component_name.iter().cloned().collect(),
                    &ApplicationComponentSelectMode::CurrentDir,
                )
                .await?;
        }

        let no_matches = component_views.is_empty();
        for component_view in component_views {
            self.ctx
                .log_handler()
                .log_output(ComponentGetView(component_view))?;
            logln("");
        }

        if no_matches {
            if revision.is_some() && selected_components.component_names.len() == 1 {
                let current = self
                    .get_current_deployed_server_component_by_name(
                        &selected_components.environment,
                        &selected_components.component_names[0],
                    )
                    .await;
                if let Ok(Some(current)) = current {
                    log_error(format!(
                        "Component revision not found, current deployed revision: {}",
                        current.revision.to_string().log_color_highlight()
                    ));
                } else {
                    log_error("Component revision not found");
                }
            } else {
                log_error("Component not found");
            }

            bail!(NonSuccessfulExit)
        }

        Ok(())
    }

    async fn cmd_update_agents(
        &self,
        component_name: Option<ComponentName>,
        update_mode: AgentUpdateMode,
        await_update: bool,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        let components = self.components_for_deploy_args(component_name).await?;
        self.update_agents_by_components(&components, update_mode, await_update, disable_wakeup)
            .await?;

        Ok(())
    }

    async fn cmd_redeploy_agents(
        &self,
        component_name: Option<ComponentName>,
    ) -> anyhow::Result<()> {
        let components = self.components_for_deploy_args(component_name).await?;
        self.redeploy_agents_by_components(&components).await?;

        Ok(())
    }

    async fn components_for_deploy_args(
        &self,
        component_name: Option<ComponentName>,
    ) -> anyhow::Result<Vec<ComponentDto>> {
        let clients = self.ctx.golem_clients().await?;

        let selected_component_names = self
            .opt_select_components_by_app_dir_or_name(component_name.as_ref())
            .await?;

        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::ManifestOnly)
            .await?;
        let current_deployment = environment.current_deployment_or_err()?;

        let mut components = Vec::with_capacity(selected_component_names.component_names.len());
        for component_name in &selected_component_names.component_names {
            match clients
                .component
                .get_deployment_component(
                    &environment.environment_id.0,
                    current_deployment.revision.into(),
                    &component_name.0,
                )
                .await
                .map_service_error_not_found_as_opt()?
            {
                Some(component) => {
                    components.push(component);
                }
                None => {
                    log_error(format!(
                        "Component {} is not deployed!",
                        component_name.0.log_color_highlight()
                    ));
                    bail!(NonSuccessfulExit);
                }
            }
        }
        Ok(components)
    }

    async fn cmd_manifest_trace(
        &self,
        component_names: OptionalComponentNames,
        build: bool,
    ) -> anyhow::Result<()> {
        if build {
            self.ctx
                .app_handler()
                .build(
                    &BuildConfig::new(),
                    component_names.component_name.clone(),
                    &ApplicationComponentSelectMode::All,
                )
                .await?;
        }
        self.ctx
            .app_handler()
            .must_select_components(
                component_names.component_name,
                &ApplicationComponentSelectMode::All,
            )
            .await?;

        let mut app_ctx = self.ctx.app_context_lock_mut().await?;
        let app_ctx = app_ctx.some_or_err_mut()?;

        let component_names = app_ctx
            .selected_component_names()
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        for component_name in component_names {
            log_action(
                "Showing",
                format!(
                    "manifest trace for {}",
                    component_name.as_str().log_color_highlight()
                ),
            );
            let _indent = self.ctx.log_handler().decorated_indent_primary();

            let agents = if app_ctx
                .application()
                .component(&component_name)
                .wasm()
                .exists()
            {
                let agent_types = extract_and_store_component_metadata(
                    &BuildContext::new(app_ctx, &BuildConfig::new()),
                    &component_name,
                )
                .await?
                .agent_types;
                let mapping = agent_types
                    .iter()
                    .map(|agent_type| (agent_type.type_name.clone(), component_name.clone()))
                    .collect::<BTreeMap<_, _>>();
                let resolved_agents = app_ctx.application().resolve_agents(&mapping)?;
                mapping
                    .into_keys()
                    .filter_map(|agent_type_name| {
                        let properties = resolved_agents
                            .agent(&agent_type_name)?
                            .layer_properties()
                            .with_compacted_traces();
                        Some((agent_type_name, properties))
                    })
                    .collect()
            } else {
                log_warn_action(
                    "Skipping",
                    format!(
                        "the agent traces of {}, because the component is not built; build it or pass --build to see them",
                        component_name.as_str().log_color_highlight()
                    ),
                );
                BTreeMap::new()
            };

            self.ctx
                .log_handler()
                .log_output(ComponentManifestTraceView {
                    component_name: component_name.clone(),
                    properties: app_ctx
                        .application()
                        .component(&component_name)
                        .layer_properties()
                        .with_compacted_traces(),
                    agents,
                })?
        }

        Ok(())
    }

    pub async fn update_agents_by_components(
        &self,
        components: &[ComponentDto],
        update: AgentUpdateMode,
        await_updates: bool,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        if components.is_empty() {
            return Ok(());
        }

        log_action("Updating", format!("existing agents using {update} mode"));
        let _indent = LogIndent::new();

        let mut update_results = TryUpdateAllWorkersView::default();
        for component in components {
            let result = self
                .ctx
                .agent_handler()
                .update_component_agents(
                    component,
                    update,
                    component.revision,
                    await_updates,
                    disable_wakeup,
                )
                .await?;
            update_results.extend(result);
        }

        let has_errors = !update_results.errors.is_empty();

        self.ctx.log_handler().log_output(update_results)?;

        if has_errors {
            bail!(NonSuccessfulExit);
        }

        Ok(())
    }

    pub async fn redeploy_agents_by_components(
        &self,
        components: &[ComponentDto],
    ) -> anyhow::Result<()> {
        if components.is_empty() {
            return Ok(());
        }

        log_action("Redeploying", "existing agents");
        let _indent = LogIndent::new();

        // Best-effort, like updating: per-agent failures are collected and reported together,
        // only failures of listing the agents abort the whole operation.
        let mut agents = Vec::new();
        let mut errors = Vec::new();
        for component in components {
            let result = self
                .ctx
                .agent_handler()
                .redeploy_component_agents(component)
                .await?;
            for (agent_id, recreated_agent_id, from_revision) in result.succeeded {
                agents.push(AgentRedeploymentMeta {
                    component_name: component.component_name.clone(),
                    agent_id,
                    recreated_agent_id,
                    from_revision,
                    revision: component.revision,
                });
            }
            errors.extend(result.errors);
        }

        let has_errors = !errors.is_empty();

        self.ctx.log_handler().log_output(AgentRedeployResult {
            redeployed: !has_errors,
            agents,
            errors,
        })?;

        if has_errors {
            bail!(NonSuccessfulExit);
        }

        Ok(())
    }

    pub async fn delete_agents(&self, components: &[ComponentDto]) -> anyhow::Result<()> {
        if components.is_empty() {
            return Ok(());
        }

        log_action("Deleting", "existing agents");
        let _indent = LogIndent::new();

        // NOTE: for now we naively keep deleting in a loop until we do not find any more agents,
        //       we do so to help a bit with pending invocations or currently running worker creations,
        //       but this is not a 100% guarantee.
        //       Deleting is best-effort: per-agent failures are collected and reported together.
        //       Only successful deletes count as progress, so agents that keep failing do not
        //       keep the loop alive; an agent that fails first and gets deleted in a later round
        //       is not reported as an error.
        let mut agents = Vec::new();
        let mut errors: Vec<AgentActionError> = Vec::new();
        let mut deleted_any = true;
        let mut first_round = true;
        while deleted_any {
            deleted_any = false;
            for component in components {
                let result = self
                    .ctx
                    .agent_handler()
                    .delete_component_agents(component, first_round)
                    .await?;
                if !result.succeeded.is_empty() {
                    deleted_any = true;
                }
                for agent_id in result.succeeded {
                    errors.retain(|error| !error.is_for(&component.component_name, &agent_id));
                    agents.push(AgentDeletionMeta {
                        component_name: component.component_name.clone(),
                        agent_id,
                    });
                }
                for error in result.errors {
                    errors.retain(|existing| {
                        !existing.is_for(&error.component_name, &error.agent_id)
                    });
                    errors.push(error);
                }
            }
            first_round = false;
        }

        let has_errors = !errors.is_empty();

        self.ctx.log_handler().log_output(AgentDeleteAllView {
            deleted: !has_errors,
            agents,
            errors,
        })?;

        if has_errors {
            bail!(NonSuccessfulExit);
        }

        Ok(())
    }

    pub async fn opt_select_components_by_app_dir_or_name(
        &self,
        component_name: Option<&ComponentName>,
    ) -> anyhow::Result<SelectedComponents> {
        self.select_components_by_app_dir_or_name_internal(component_name, None, true)
            .await
    }

    pub async fn must_select_components_by_app_dir_or_name(
        &self,
        component_name: Option<&ComponentName>,
    ) -> anyhow::Result<SelectedComponents> {
        self.select_components_by_app_dir_or_name_internal(component_name, None, false)
            .await
    }

    pub async fn must_select_components_by_app_dir_or_name_for_environment(
        &self,
        component_name: Option<&ComponentName>,
        environment_reference: Option<&EnvironmentReference>,
    ) -> anyhow::Result<SelectedComponents> {
        self.select_components_by_app_dir_or_name_internal(
            component_name,
            environment_reference,
            false,
        )
        .await
    }

    async fn select_components_by_app_dir_or_name_internal(
        &self,
        component_name: Option<&ComponentName>,
        environment_reference_override: Option<&EnvironmentReference>,
        allow_no_matches: bool,
    ) -> anyhow::Result<SelectedComponents> {
        fn non_empty<'a>(name: &'a str, value: &'a str) -> anyhow::Result<&'a str> {
            if value.is_empty() {
                log_error(format!("Missing {name} part in component name!"));
                logln("");
                log_text_view(&ComponentNameHelp);
                bail!(NonSuccessfulExit);
            }
            Ok(value)
        }

        fn validated<'a, T>(name: &'a str, value: &'a str) -> anyhow::Result<T>
        where
            T: FromStr<Err = String>,
        {
            let value = non_empty(name, value)?;
            match T::from_str(value) {
                Ok(value) => Ok(value),
                Err(err) => {
                    log_error(format!(
                        "Invalid {name} part in component name, value: {value}, error: {err}",
                        name = name.log_color_highlight(),
                        value = value.log_color_error_highlight(),
                        err = err.log_color_error_highlight()
                    ));
                    logln("");
                    log_text_view(&ComponentNameHelp);
                    bail!(NonSuccessfulExit);
                }
            }
        }

        fn validated_account(value: &str) -> anyhow::Result<String> {
            Ok(non_empty("account", value)?.to_string())
        }

        fn validated_application(value: &str) -> anyhow::Result<ApplicationName> {
            validated("application", value)
        }

        fn validated_environment(value: &str) -> anyhow::Result<EnvironmentName> {
            validated("environment", value)
        }

        fn validated_component(value: &str) -> anyhow::Result<ComponentName> {
            Ok(ComponentName(non_empty("component", value)?.to_string()))
        }

        self.ctx.silence_app_context_init().await;

        let (environment_reference, component_name): (
            Option<EnvironmentReference>,
            Option<ComponentName>,
        ) = {
            match component_name {
                Some(component_name) => {
                    let segments = component_name.0.split("/").collect::<Vec<_>>();
                    match segments.len() {
                        1 => (None, Some(validated_component(segments[0])?)),
                        2 => (
                            Some(EnvironmentReference::Environment {
                                environment_name: validated_environment(segments[0])?,
                            }),
                            Some(validated_component(segments[1])?),
                        ),
                        3 => (
                            Some(EnvironmentReference::ApplicationEnvironment {
                                application_name: validated_application(segments[0])?,
                                environment_name: validated_environment(segments[1])?,
                            }),
                            Some(validated_component(segments[2])?),
                        ),
                        4 => (
                            Some(EnvironmentReference::AccountApplicationEnvironment {
                                account_email: validated_account(segments[0])?,
                                application_name: validated_application(segments[1])?,
                                environment_name: validated_environment(segments[2])?,
                            }),
                            Some(validated_component(segments[3])?),
                        ),
                        _ => {
                            log_error(format!(
                                "Failed to parse component name: {}",
                                component_name.0.log_color_error_highlight()
                            ));
                            logln("");
                            log_text_view(&ComponentNameHelp);
                            bail!(NonSuccessfulExit);
                        }
                    }
                }
                None => (None, None),
            }
        };

        let app_select_success = self
            .ctx
            .app_handler()
            .opt_select_components_allow_not_found(
                component_name.clone().into_iter().collect(),
                &ApplicationComponentSelectMode::CurrentDir,
            )
            .await?;

        let selected_component_names = {
            if app_select_success {
                let app_ctx = self.ctx.app_context_lock().await;
                app_ctx
                    .opt()?
                    .map(|app_ctx| {
                        app_ctx
                            .selected_component_names()
                            .iter()
                            .map(|cn| ComponentName::try_from(cn.as_str()))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()
                    .map_err(|err| anyhow!(err))?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
            } else {
                component_name.clone().into_iter().collect::<Vec<_>>()
            }
        };

        if selected_component_names.is_empty() && component_name.is_none() && !allow_no_matches {
            log_error(
                "No components were selected based on the current directory an no component was requested.",
            );
            logln("");
            logln(
                "Please specify a requested component name or switch to an application directory!",
            );
            logln("");
            bail!(NonSuccessfulExit);
        }

        let environment_reference =
            environment_reference_override.or(environment_reference.as_ref());
        let environment = self
            .ctx
            .environment_handler()
            .resolve_opt_environment_reference(EnvironmentResolveMode::Any, environment_reference)
            .await?;

        Ok(SelectedComponents {
            environment,
            component_names: selected_component_names,
        })
    }

    pub async fn component_by_name_with_auto_deploy(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_match_kind: ComponentNameMatchKind,
        component_name: &ComponentName,
        component_revision_selection: Option<ComponentRevisionSelection>,
        post_deploy_args: Option<&PostDeployArgs>,
        repl_bridge_sdk_target: Option<GuestLanguage>,
        skip_build: bool,
    ) -> anyhow::Result<ComponentDto> {
        if post_deploy_args.is_some_and(|da| da.is_any_set(self.ctx.deploy_args())) {
            self.ctx
                .app_handler()
                .deploy(DeployConfig {
                    plan: false,
                    stage: false,
                    approve_staging_steps: false,
                    full_diff: false,
                    force_build: None,
                    post_deploy_args: post_deploy_args
                        .cloned()
                        .unwrap_or_else(PostDeployArgs::none),
                    repl_bridge_sdk_target,
                    skip_build,
                })
                .await?;
        }

        match self
            .resolve_component(environment, component_name, component_revision_selection)
            .await?
        {
            Some(component) => Ok(component),
            None => {
                let should_deploy = match component_match_kind {
                    ComponentNameMatchKind::AppCurrentDir => true,
                    ComponentNameMatchKind::App => true,
                    ComponentNameMatchKind::Unknown => false,
                };

                if !should_deploy {
                    logln("");
                    log_error(format!(
                        "Component {} not found, and not part of the current application",
                        component_name.0.log_color_highlight()
                    ));

                    let app_ctx = self.ctx.app_context_lock().await;
                    if let Some(app_ctx) = app_ctx.opt()? {
                        logln("");
                        app_ctx.log_dynamic_help(&DynamicHelpSections::show_components())?
                    }

                    bail!(NonSuccessfulExit)
                }

                if self
                    .ctx
                    .interactive_handler()
                    .confirm_auto_deploy_component(component_name)?
                {
                    log_action(
                        "Auto deploying application",
                        format!(
                            "for creating missing component {}",
                            component_name.0.log_color_highlight()
                        ),
                    );
                    self.ctx
                        .app_handler()
                        .deploy(DeployConfig {
                            plan: false,
                            stage: false,
                            approve_staging_steps: false,
                            full_diff: false,
                            force_build: None,
                            post_deploy_args: PostDeployArgs::none(),
                            repl_bridge_sdk_target,
                            skip_build,
                        })
                        .await?;

                    let environment = self
                        .ctx
                        .environment_handler()
                        .resolve_environment(EnvironmentResolveMode::ManifestOnly)
                        .await?;

                    self.ctx
                        .component_handler()
                        .resolve_component(&environment, component_name, None)
                        .await?
                        .ok_or_else(|| {
                            anyhow!("Component ({}) not found after deployment", component_name)
                        })
                } else {
                    bail!(NonSuccessfulExit)
                }
            }
        }
    }

    pub async fn resolve_component(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
        component_revision_selection: Option<ComponentRevisionSelection>,
    ) -> anyhow::Result<Option<ComponentDto>> {
        let component = self
            .get_current_deployed_server_component_by_name(environment, component_name)
            .await?;

        match (component, component_revision_selection) {
            (Some(component), Some(component_revision_selection)) => {
                let revision = match component_revision_selection {
                    ComponentRevisionSelection::ByAgentId(environment_id, agent_id) => self
                        .ctx
                        .agent_handler()
                        .agent_metadata(environment_id, &component.component_name, &agent_id)
                        .await?
                        .map(|worker_metadata| worker_metadata.component_revision),
                    ComponentRevisionSelection::ByExplicitRevision(revision) => Some(revision),
                };

                match revision {
                    Some(revision) => {
                        let component = self
                            .get_component_revision_by_id(&component.id, revision)
                            .await?;

                        Ok(Some(component))
                    }
                    None => Ok(Some(component)),
                }
            }
            (Some(component), None) => Ok(Some(component)),
            (None, _) => Ok(None),
        }
    }

    pub async fn resolve_manifest_components_and_tools(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        resolved_tool_grants: &ResolvedToolGrants,
        ambient_tools: &[golem_common::model::deployment::DeploymentPlanAmbientToolEntry],
    ) -> anyhow::Result<ResolvedManifestComponentsAndTools> {
        let (component_names, declared_agents, has_remote_tools, package_calls) = {
            let app_ctx = self.ctx.app_context_lock().await;
            let app = app_ctx.some_or_err()?;
            (
                app.component_names().into_iter().collect::<Vec<_>>(),
                app.application()
                    .agent_ids()
                    .cloned()
                    .collect::<BTreeSet<_>>(),
                app.application()
                    .remote_release_references()
                    .next()
                    .is_some(),
                app.installed_package_calls.clone(),
            )
        };

        let mut components = BTreeMap::<ComponentName, ComponentDeployProperties>::new();
        for component_name in component_names {
            let properties = self.component_deploy_properties(&component_name).await?;
            warn_about_initial_cards_without_identity_read(
                environment,
                &component_name,
                &properties,
            );
            components.insert(component_name, properties);
        }

        self.resolve_manifest_tool_middlewares(&mut components)
            .await?;

        let mut exported_agents = HashMap::<AgentTypeName, Vec<ComponentName>>::new();
        for (component_name, properties) in &components {
            for agent_type in &properties.agent_types {
                exported_agents
                    .entry(agent_type.type_name.clone())
                    .or_default()
                    .push(component_name.clone());
            }
        }

        let mut missing_calls = Vec::new();
        for (package, calls) in package_calls {
            for agent in calls {
                if !exported_agents.contains_key(&agent) {
                    missing_calls.push(format!("{agent} (required by {package:?})"));
                }
            }
        }
        anyhow::ensure!(
            missing_calls.is_empty(),
            "Missing agent types required by installed packages: {}",
            missing_calls.join(", ")
        );

        let unknown_declared_agents = declared_agents
            .into_iter()
            .filter(|declared_agent| !exported_agents.contains_key(declared_agent))
            .collect::<BTreeSet<_>>();

        let (
            remote_tools,
            tools_to_publish,
            environment_tool_middleware_bindings,
            agent_tool_middleware_bindings,
        ) = self
            .resolve_manifest_tool_deployments(
                environment,
                resolved_tool_grants,
                &mut components,
                &unknown_declared_agents,
                has_remote_tools,
                ambient_tools,
            )
            .await?;

        self.apply_local_observability_overlay(environment, &mut components)
            .await;

        Ok(ResolvedManifestComponentsAndTools {
            components,
            remote_tools,
            tools_to_publish,
            environment_tool_middleware_bindings,
            agent_tool_middleware_bindings,
        })
    }

    async fn apply_local_observability_overlay(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        components: &mut BTreeMap<ComponentName, ComponentDeployProperties>,
    ) {
        if !self.ctx.uses_local_server() {
            return;
        }

        let client = LocalObservabilityClient::new(
            self.ctx.file_download_client().clone(),
            self.ctx.worker_service_url().clone(),
        );
        match client.capability().await {
            Ok(Some(capability)) if capability.status == LocalObservabilityStatus::Ready => {
                let endpoint = self
                    .ctx
                    .worker_service_url()
                    .as_str()
                    .trim_end_matches('/')
                    .to_string();
                for properties in components.values_mut() {
                    inject_local_metrics_plugin(
                        &mut properties.agent_type_configs,
                        &capability,
                        &endpoint,
                        environment.environment_id.0,
                    );
                }
            }
            Ok(Some(capability)) if capability.status == LocalObservabilityStatus::Failed => {
                log_warn_action(
                    "Local metrics unavailable",
                    capability
                        .message
                        .unwrap_or_else(|| "the local collector failed to start".to_string()),
                );
            }
            Ok(Some(_)) | Ok(None) => {}
            Err(error) => log_warn_action(
                "Local metrics unavailable",
                format!("could not discover the local collector: {error}"),
            ),
        }
    }

    async fn resolve_manifest_tool_middlewares(
        &self,
        components: &mut BTreeMap<ComponentName, ComponentDeployProperties>,
    ) -> anyhow::Result<()> {
        let app_ctx = self.ctx.app_context_lock().await;
        let app = app_ctx.some_or_err()?.application();
        let mut discovered = BTreeMap::<ToolMiddlewareName, ComponentName>::new();

        for (component_name, properties) in components.iter() {
            for definition in &properties.tool_middlewares {
                validate_tool_middleware(definition).map_err(|errors| {
                    anyhow!(
                        "Invalid tool middleware '{}' exported by component '{}': {}",
                        definition.name,
                        component_name,
                        errors.into_iter().map(|error| error.to_string()).join("; ")
                    )
                })?;
                let name = ToolMiddlewareName::try_from(definition.name.as_str())
                    .map_err(anyhow::Error::msg)?;
                if discovered
                    .insert(name.clone(), component_name.clone())
                    .is_some()
                {
                    bail!("Tool middleware '{name}' is exported by multiple components");
                }
            }
        }

        for (name, declaration) in app.tool_middleware_declarations() {
            if declaration.value.release.is_some() {
                continue;
            }
            let component_name = discovered.get(name).with_context(|| {
                format!("Tool middleware '{name}' is declared but is not exported by any component")
            })?;
            if let Some(selected) = declaration.value.component.as_ref()
                && selected != component_name
            {
                bail!(
                    "Tool middleware '{}' selects component '{}' but is exported by component '{}'",
                    name,
                    selected,
                    component_name
                );
            }
            let provision = app.resolve_tool_middleware_provision(name, Some(component_name))?;
            let config = ToolManifestProvisionConfig {
                config: NormalizedJsonValue::new(resolve_json_value(
                    "tool middleware",
                    name.as_str(),
                    "tool middleware config",
                    provision
                        .properties
                        .config
                        .unwrap_or_else(|| serde_json::json!({})),
                )?),
                env: resolve_env_vars("tool middleware", name.as_str(), &provision.properties.env)?,
                files: provision.properties.files,
                plugins: resolve_plugin_parameters(
                    "tool middleware",
                    name.as_str(),
                    &provision.properties.plugins,
                )?,
            };
            components
                .get_mut(component_name)
                .expect("discovered middleware component must exist")
                .tool_middleware_provision_configs
                .insert(name.clone(), config);
        }

        for (name, component_name) in discovered {
            if !app.tool_middleware_declarations().contains_key(&name) {
                bail!(
                    "Tool middleware '{}' exported by component '{}' has no matching top-level declaration",
                    name,
                    component_name
                );
            }
        }
        Ok(())
    }

    async fn resolve_manifest_tool_deployments(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        resolved_tool_grants: &ResolvedToolGrants,
        components: &mut BTreeMap<ComponentName, ComponentDeployProperties>,
        unknown_declared_agents: &BTreeSet<AgentTypeName>,
        has_remote_tools: bool,
        ambient_tools: &[golem_common::model::deployment::DeploymentPlanAmbientToolEntry],
    ) -> anyhow::Result<(
        RemoteToolDeploymentPlan,
        BTreeSet<ToolName>,
        BTreeMap<ToolName, ToolBindingInput>,
        BTreeMap<AgentTypeName, BTreeMap<ToolName, ToolBindingInput>>,
    )> {
        let plugin_grants = if has_remote_tools {
            self.ctx
                .environment_handler()
                .plugin_grants(environment)
                .await?
        } else {
            HashMap::new()
        };
        let app_ctx = self.ctx.app_context_lock().await;
        let app = app_ctx.some_or_err()?.application();
        let ambient_names = ambient_tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<BTreeSet<_>>();
        // A default tool is left to the server when the server has a native tool with its name.
        let native_default_tools = app.default_tools_with_a_native_tool(&ambient_names);
        let tool_declarations = app.deployed_tool_declarations(&native_default_tools);
        let mut issues = Vec::new();
        let mut implementations = BTreeMap::<ToolName, Vec<DiscoveredToolImplementation>>::new();

        for agent_name in unknown_declared_agents {
            issues.push(ToolValidationIssue::error(
                ToolValidationPhase::BindingReferences,
                ToolValidationCode::UnknownAgentReference,
                ToolEntityPath::agent(agent_name, "agents"),
                app.agent_declaration_source(agent_name)
                    .map(std::path::Path::to_path_buf),
                "Manifest declares an agent that is not exported by any component",
            ));
        }

        for (component_name, properties) in components.iter() {
            for definition in &properties.tools {
                let Some(raw_name) = definition.name() else {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::StructuralMetadata,
                        ToolValidationCode::InvalidDefinition,
                        ToolEntityPath::tool("<missing>", "definition.commands"),
                        Some(app.component(component_name).source().to_path_buf()),
                        format!("Component '{component_name}' exports a tool without a root name"),
                    ));
                    continue;
                };
                let name = match ToolName::try_from(raw_name) {
                    Ok(name) => name,
                    Err(message) => {
                        issues.push(ToolValidationIssue::error(
                            ToolValidationPhase::StructuralMetadata,
                            ToolValidationCode::InvalidName,
                            ToolEntityPath::tool(raw_name, "definition.name"),
                            Some(app.component(component_name).source().to_path_buf()),
                            message,
                        ));
                        continue;
                    }
                };
                if let Some(declaration) = tool_declarations.get(&name)
                    && declaration
                        .value
                        .component
                        .as_ref()
                        .is_some_and(|selected| selected != component_name)
                {
                    continue;
                }
                if let Err(errors) = validate_tool(definition) {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::StructuralMetadata,
                        ToolValidationCode::InvalidDefinition,
                        ToolEntityPath::tool(&name, "definition"),
                        Some(app.component(component_name).source().to_path_buf()),
                        errors.into_iter().map(|error| error.to_string()).join("; "),
                    ));
                    continue;
                }
                implementations
                    .entry(name)
                    .or_default()
                    .push(DiscoveredToolImplementation {
                        definition: definition.clone(),
                        implementation: ToolImplementationSource::Component {
                            component_name: component_name.clone(),
                        },
                        diagnostic_source: Some(
                            app.component(component_name).source().to_path_buf(),
                        ),
                    });
            }
        }

        for (tool_name, declaration) in &tool_declarations {
            let Some(release) = declaration.value.release.as_ref() else {
                continue;
            };
            let release_reference = release.to_release_reference().map_err(anyhow::Error::msg)?;
            let grant = resolved_tool_grants.get(&release_reference);
            let Some(grant) = grant else {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                    ToolValidationCode::ReleaseNotGranted,
                    ToolEntityPath::tool(tool_name, "tools.release"),
                    Some(declaration.source.clone()),
                    "Published tool release was not found among the active grants for this environment",
                ));
                continue;
            };
            if &grant.release.name != tool_name {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                    ToolValidationCode::InvalidName,
                    ToolEntityPath::tool(tool_name, "tools.release"),
                    Some(declaration.source.clone()),
                    format!(
                        "Declaration key must equal resolved published tool name '{}'",
                        grant.release.name
                    ),
                ));
            }
            if let Err(errors) = validate_tool(&grant.release.definition) {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::StructuralMetadata,
                    ToolValidationCode::InvalidDefinition,
                    ToolEntityPath::tool(tool_name, "definition"),
                    Some(declaration.source.clone()),
                    errors.into_iter().map(|error| error.to_string()).join("; "),
                ));
                continue;
            }
            implementations.entry(tool_name.clone()).or_default().push(
                DiscoveredToolImplementation {
                    definition: grant.release.definition.clone(),
                    implementation: ToolImplementationSource::RemoteRelease {
                        grant: Box::new(grant.clone()),
                    },
                    diagnostic_source: Some(declaration.source.clone()),
                },
            );
        }

        for (tool_name, declaration) in &tool_declarations {
            if declaration.value.release.is_none() && !implementations.contains_key(tool_name) {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                    ToolValidationCode::MissingImplementation,
                    ToolEntityPath::tool(tool_name, "tools"),
                    Some(declaration.source.clone()),
                    "Tool is declared but is not exported by any component",
                ));
            }
        }

        for (tool_name, sources) in &implementations {
            if !tool_declarations.contains_key(tool_name) {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                    ToolValidationCode::MissingDeclaration,
                    ToolEntityPath::tool(tool_name, "definition.name"),
                    sources
                        .first()
                        .and_then(|source| source.diagnostic_source.clone()),
                    "Discovered tool has no matching top-level declaration",
                ));
            }
            if sources.len() > 1 {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                    ToolValidationCode::DuplicateImplementation,
                    ToolEntityPath::tool(tool_name, "definition.name"),
                    None,
                    format!(
                        "Tool is exported by multiple components: {}",
                        sources
                            .iter()
                            .map(|source| match &source.implementation {
                                ToolImplementationSource::Component { component_name } =>
                                    component_name.as_str(),
                                ToolImplementationSource::RemoteRelease { .. } => "remote release",
                            })
                            .join(", ")
                    ),
                ));
            }
        }

        let agent_components = components
            .iter()
            .flat_map(|(component_name, properties)| {
                properties
                    .agent_types
                    .iter()
                    .map(move |agent| (agent.type_name.clone(), component_name.clone()))
            })
            .collect::<BTreeMap<_, _>>();
        let resolved_agents = app.resolve_agents(&agent_components)?;
        let environment_tool_bindings =
            app.deployed_environment_tool_bindings(&native_default_tools);
        let has_mcp_imports = app
            .mcp_imports(app.environment_name())
            .is_some_and(|imports| !imports.is_empty());
        validate_tool_binding_references(
            &mut issues,
            environment_tool_bindings.keys(),
            "environments.tools",
            None,
            app.selected_environment_source(),
            &implementations,
            &ambient_names,
            has_mcp_imports,
        );
        for agent_name in agent_components.keys() {
            if let Some(agent) = resolved_agents.agent(agent_name) {
                validate_tool_binding_references(
                    &mut issues,
                    agent.tool_bindings().keys(),
                    "agents.tools",
                    Some(agent_name),
                    Some(agent.source()),
                    &implementations,
                    &ambient_names,
                    has_mcp_imports,
                );
            }
        }
        let mut dynamic_environment_bindings = BTreeMap::new();
        let mut dynamic_agent_bindings = BTreeMap::new();
        if has_mcp_imports {
            for (raw_name, state) in &environment_tool_bindings {
                if let Ok(name) = ToolName::try_from(raw_name.as_str())
                    && !implementations.contains_key(&name)
                    && !ambient_names.contains(&name)
                {
                    dynamic_environment_bindings.insert(
                        name.clone(),
                        resolve_dynamic_tool_binding_input(
                            &mut issues,
                            &name,
                            state,
                            "environments.tools",
                            None,
                            app.selected_environment_source(),
                        ),
                    );
                }
            }
            for agent_name in agent_components.keys() {
                let Some(agent) = resolved_agents.agent(agent_name) else {
                    continue;
                };
                for (raw_name, state) in agent.tool_bindings() {
                    if let Ok(name) = ToolName::try_from(raw_name.as_str())
                        && !implementations.contains_key(&name)
                        && !ambient_names.contains(&name)
                    {
                        dynamic_agent_bindings
                            .entry(agent_name.clone())
                            .or_insert_with(BTreeMap::new)
                            .insert(
                                name.clone(),
                                resolve_dynamic_tool_binding_input(
                                    &mut issues,
                                    &name,
                                    state,
                                    "agents.tools",
                                    Some(agent_name),
                                    Some(agent.source()),
                                ),
                            );
                    }
                }
            }
        }
        let mut used_tools = BTreeSet::new();
        for component_name in app.component_names() {
            let component = app.component(component_name);
            validate_tool_binding_references(
                &mut issues,
                component.layer_properties().tool_bindings.value().keys(),
                "components.tools",
                None,
                Some(component.source()),
                &implementations,
                &ambient_names,
                false,
            );
            used_tools.extend(
                app.component(component_name)
                    .layer_properties()
                    .tool_bindings
                    .value()
                    .keys()
                    .filter_map(|name| ToolName::try_from(name.as_str()).ok()),
            );
            for dependency in &app.component(component_name).properties().dependencies {
                if let ComponentDependency::Tool { tool_name, .. } = dependency {
                    used_tools.insert(tool_name.clone());
                }
            }
        }
        used_tools.extend(
            app.selected_published_tools()
                .filter_map(|name| ToolName::try_from(name).ok()),
        );
        for agent_name in agent_components.keys() {
            if let Some(agent) = resolved_agents.agent(agent_name) {
                used_tools.extend(
                    agent
                        .tool_bindings()
                        .keys()
                        .filter_map(|name| ToolName::try_from(name.as_str()).ok()),
                );
            }
        }
        for (_, _, targets) in app.bridge_sdks().for_all_used_modes() {
            let Some(tool_targets) = targets.tools.as_ref() else {
                continue;
            };
            let matchers = tool_targets.clone().into_set();
            if matchers.contains("*") {
                used_tools.extend(app.tool_declarations().keys().cloned());
                break;
            }
            for matcher in matchers {
                if app
                    .component_names()
                    .any(|component_name| component_name.as_str() == matcher)
                {
                    used_tools.extend(
                        implementations
                            .iter()
                            .filter(|(_, sources)| {
                                sources.iter().any(|source| {
                                    source.implementation.local_component_name().is_some_and(
                                        |component_name| component_name.as_str() == matcher,
                                    )
                                })
                            })
                            .map(|(tool_name, _)| tool_name.clone()),
                    );
                } else if let Ok(tool_name) = ToolName::try_from(matcher) {
                    used_tools.insert(tool_name);
                }
            }
        }
        for (tool_name, declaration) in app.tool_declarations() {
            if !used_tools.contains(tool_name) {
                issues.push(ToolValidationIssue::warning(
                    ToolValidationPhase::BindingReferences,
                    ToolValidationCode::UnusedDeclaration,
                    ToolEntityPath::tool(tool_name, "tools"),
                    Some(declaration.source.clone()),
                    "Tool declaration is not referenced by a component dependency, agent binding, bridge target, or publication",
                ));
            }
        }

        let local_owner = &environment.server_environment.owner_account_email;
        let mut configs_by_component =
            BTreeMap::<ComponentName, BTreeMap<ToolName, ToolManifestDeploymentConfig>>::new();
        let mut remote_tool_deployments = BTreeMap::new();
        let mut diffable_remote_tool_deployments = BTreeMap::new();
        let mut pending_remote_initial_files = Vec::new();

        let manifest_environment_tool_bindings = app.environment_tool_bindings();
        for ambient in ambient_tools {
            if implementations.contains_key(&ambient.name)
                || app.tool_declarations().contains_key(&ambient.name)
            {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                    ToolValidationCode::DuplicateImplementation,
                    ToolEntityPath::tool(&ambient.name, "agents.tools"),
                    None,
                    "Ambient tool collides with an application tool; ambient tools must not have top-level declarations",
                ));
                continue;
            }

            // The server keeps its own environment binding for a native tool. When the native
            // tool takes the place of a default tool, the environment binding that the manifest
            // gives the tool goes to each agent type and to each bound component, so that its
            // limits stay.
            let manifest_environment_binding = native_default_tools
                .contains(&ambient.name)
                .then(|| manifest_environment_tool_bindings.get(ambient.name.as_str()))
                .flatten()
                .and_then(|state| {
                    resolve_tool_binding_input(
                        &mut issues,
                        &ambient.name,
                        &ambient.definition,
                        &ambient.owner_account_email,
                        state,
                        "environments.tools",
                        None,
                        app.selected_environment_source(),
                    )
                });
            let manifest_environment_binding_path = format!(
                "environments.{}.tools.{}",
                app.environment_name(),
                ambient.name
            );
            if manifest_environment_binding.is_some() {
                log_action(
                    "Applying",
                    format!(
                        "{} to each agent type, because the server keeps its own environment binding for its native tool {}",
                        manifest_environment_binding_path.log_color_highlight(),
                        ambient.name.as_str().log_color_highlight()
                    ),
                );
            }

            let agent_bindings = native_tool_agent_bindings(
                &mut issues,
                ambient,
                manifest_environment_binding
                    .as_ref()
                    .map(|binding| (binding, manifest_environment_binding_path.as_str())),
                agent_components.keys().map(|agent_name| {
                    let binding = resolved_agents.agent(agent_name).and_then(|agent| {
                        agent
                            .tool_bindings()
                            .get(ambient.name.as_str())
                            .map(|state| (state.clone(), agent.source().to_path_buf()))
                    });
                    (agent_name.clone(), binding)
                }),
            );
            let mut component_bindings = BTreeMap::new();
            for component_name in app.component_names() {
                let component = app.component(component_name);
                let Some(state) = component
                    .layer_properties()
                    .tool_bindings
                    .value()
                    .get(ambient.name.as_str())
                else {
                    continue;
                };
                if let Some(binding) = resolve_tool_binding_input(
                    &mut issues,
                    &ambient.name,
                    &ambient.definition,
                    &ambient.owner_account_email,
                    state,
                    "components.tools",
                    None,
                    Some(component.source()),
                ) {
                    let binding = match &manifest_environment_binding {
                        Some(environment) => {
                            environment_binding_through_owner(environment, Some(binding))
                        }
                        None => binding,
                    };
                    component_bindings.insert(component_name.clone(), binding);
                }
            }
            diffable_remote_tool_deployments.insert(
                ambient.name.to_string(),
                ambient
                    .to_diffable(
                        agent_components.keys().cloned(),
                        &agent_bindings,
                        &component_bindings,
                    )
                    .into(),
            );
            remote_tool_deployments.insert(
                ambient.name.clone(),
                RemoteToolDeployment {
                    name: ambient.name.clone(),
                    release: ToolReleaseReference::ById(ToolReleaseById {
                        release_id: ambient.release_id,
                    }),
                    provision: ambient.provision.clone(),
                    environment_binding: Some(ambient.environment_binding.clone()),
                    agent_bindings,
                    component_bindings,
                },
            );
        }

        for (tool_name, sources) in &implementations {
            let Some(source) = sources.as_slice().first() else {
                continue;
            };
            if sources.len() != 1 || !tool_declarations.contains_key(tool_name) {
                continue;
            }
            let definition = &source.definition;
            let owner = source
                .implementation
                .release_grant()
                .map(|grant| &grant.release_owner.email)
                .unwrap_or(local_owner);
            let declaration_source = tool_declarations
                .get(tool_name)
                .map(|declaration| declaration.source.clone());

            let environment_binding =
                environment_tool_bindings
                    .get(tool_name.as_str())
                    .and_then(|state| {
                        resolve_tool_binding_input(
                            &mut issues,
                            tool_name,
                            definition,
                            owner,
                            state,
                            "environments.tools",
                            None,
                            app.selected_environment_source(),
                        )
                    });
            let mut agent_bindings = BTreeMap::new();
            for agent_name in agent_components.keys() {
                let Some(agent) = resolved_agents.agent(agent_name) else {
                    continue;
                };
                let Some(state) = agent.tool_bindings().get(tool_name.as_str()) else {
                    continue;
                };
                if let Some(binding) = resolve_tool_binding_input(
                    &mut issues,
                    tool_name,
                    definition,
                    owner,
                    state,
                    "agents.tools",
                    Some(agent_name),
                    Some(agent.source()),
                ) {
                    validate_effective_tool_binding(
                        &mut issues,
                        tool_name,
                        environment_binding.as_ref(),
                        Some(&format!(
                            "environments.{}.tools.{tool_name}",
                            app.environment_name()
                        )),
                        &binding,
                        !state.secret_keys_revealable.is_empty(),
                        agent_name,
                        agent.source(),
                    );
                    agent_bindings.insert(agent_name.clone(), binding);
                }
            }

            let mut component_bindings = BTreeMap::new();
            for component_name in app.component_names() {
                let component = app.component(component_name);
                let Some(state) = component
                    .layer_properties()
                    .tool_bindings
                    .value()
                    .get(tool_name.as_str())
                else {
                    continue;
                };
                if let Some(binding) = resolve_tool_binding_input(
                    &mut issues,
                    tool_name,
                    definition,
                    owner,
                    state,
                    "components.tools",
                    None,
                    Some(component.source()),
                ) {
                    component_bindings.insert(component_name.clone(), binding);
                }
            }

            let provision = match match source.implementation.local_component_name() {
                Some(component_name) => app.resolve_tool_provision(tool_name, component_name),
                None => app.resolve_remote_tool_provision(tool_name),
            } {
                Ok(provision) => provision,
                Err(error) => {
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::LocalResolution,
                        ToolValidationCode::InvalidProvision,
                        ToolEntityPath::tool(tool_name, "tools"),
                        declaration_source,
                        format!("Failed to resolve tool provision properties: {error:#}"),
                    ));
                    continue;
                }
            };
            let mut files_valid = true;
            for file in &provision.properties.files {
                if let Err(error) = crate::model::app::InitialComponentFileSource::new(
                    &file.file.source_path,
                    &file.source,
                ) {
                    files_valid = false;
                    issues.push(ToolValidationIssue::error(
                        ToolValidationPhase::LocalResolution,
                        ToolValidationCode::InvalidProvision,
                        ToolEntityPath::tool(tool_name, "tools.files.sourcePath"),
                        Some(file.source.clone()),
                        format!(
                            "Invalid tool provision file source '{}': {error}",
                            file.file.source_path
                        ),
                    ));
                }
            }
            let config = resolve_json_value(
                "tool",
                tool_name.as_str(),
                "tool config",
                provision
                    .properties
                    .config
                    .unwrap_or_else(|| serde_json::json!({})),
            );
            let env = resolve_env_vars("tool", tool_name.as_str(), &provision.properties.env);
            let plugins = resolve_plugin_parameters(
                "tool",
                tool_name.as_str(),
                &provision.properties.plugins,
            );
            let (config, env, plugins) = match (config, env, plugins, files_valid) {
                (Ok(config), Ok(env), Ok(plugins), true) => (config, env, plugins),
                (config, env, plugins, _) => {
                    for error in [config.err(), env.err(), plugins.err()]
                        .into_iter()
                        .flatten()
                    {
                        issues.push(ToolValidationIssue::error(
                            ToolValidationPhase::LocalResolution,
                            ToolValidationCode::InvalidProvision,
                            ToolEntityPath::tool(tool_name, "tools"),
                            declaration_source.clone(),
                            format!("Failed to materialize tool provision properties: {error:#}"),
                        ));
                    }
                    continue;
                }
            };

            let manifest_config = ToolManifestDeploymentConfig {
                provision: ToolManifestProvisionConfig {
                    config: NormalizedJsonValue::new(config),
                    env,
                    files: provision.properties.files,
                    plugins,
                },
                component_bindings,
                environment_binding,
                agent_bindings,
            };

            if let Some(component_name) = source.implementation.local_component_name() {
                configs_by_component
                    .entry(component_name.clone())
                    .or_default()
                    .insert(tool_name.clone(), manifest_config);
            } else if let Some(grant) = source.implementation.release_grant() {
                let (provision, pending_files) = self
                    .materialize_remote_tool_provision(
                        tool_name,
                        &manifest_config.provision,
                        &plugin_grants,
                    )
                    .await?;
                pending_remote_initial_files.extend(pending_files);
                let request = RemoteToolDeployment {
                    name: tool_name.clone(),
                    release: ToolReleaseReference::ById(ToolReleaseById {
                        release_id: grant.release.id,
                    }),
                    provision: provision.clone(),
                    environment_binding: manifest_config.environment_binding.clone(),
                    component_bindings: manifest_config.component_bindings.clone(),
                    agent_bindings: manifest_config.agent_bindings.clone(),
                };
                let bindings = effective_remote_tool_bindings(
                    &agent_components,
                    manifest_config.environment_binding.as_ref(),
                    &manifest_config.agent_bindings,
                );
                diffable_remote_tool_deployments.insert(
                    tool_name.to_string(),
                    diff::RemoteToolDeployment {
                        release_id: grant.release.id,
                        version: grant.release.version.clone(),
                        source_digest: grant.release.source_digest,
                        owner_account_id: grant.release_owner.id,
                        owner_account_email: grant.release_owner.email.clone(),
                        metadata_version: grant.release.metadata_version.clone(),
                        metadata_digest: grant.release.metadata_digest,
                        provision: (&provision).into(),
                        component_bindings: manifest_config
                            .component_bindings
                            .iter()
                            .filter_map(|(name, binding)| {
                                diff::effective_tool_binding(
                                    manifest_config.environment_binding.as_ref(),
                                    Some(binding),
                                )
                                .map(|(binding, _)| (name.0.clone(), binding))
                            })
                            .collect(),
                        bindings,
                        environment_middleware_binding: manifest_config
                            .environment_binding
                            .as_ref()
                            .map(diff::ToolMiddlewareBindingInput::from),
                        component_middleware_bindings: manifest_config
                            .component_bindings
                            .iter()
                            .map(|(component, binding)| {
                                (
                                    component.0.clone(),
                                    diff::ToolMiddlewareBindingInput::from(binding),
                                )
                            })
                            .collect(),
                        agent_middleware_bindings: manifest_config
                            .agent_bindings
                            .iter()
                            .map(|(agent, binding)| {
                                (
                                    agent.clone(),
                                    diff::ToolMiddlewareBindingInput::from(binding),
                                )
                            })
                            .collect(),
                    }
                    .into(),
                );
                remote_tool_deployments.insert(tool_name.clone(), request);
            }
        }

        let published_tools = app
            .selected_published_tools()
            .map(ToolName::try_from)
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(anyhow::Error::msg)?;
        for tool_name in &published_tools {
            let local_count = implementations
                .get(tool_name)
                .into_iter()
                .flatten()
                .filter(|implementation| {
                    implementation
                        .implementation
                        .local_component_name()
                        .is_some()
                })
                .count();
            if local_count != 1 {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::DeclarationDiscoveryIdentity,
                    ToolValidationCode::MissingImplementation,
                    ToolEntityPath::tool(tool_name, "toolReleases"),
                    app.selected_published_tools_source()
                        .map(std::path::Path::to_path_buf),
                    format!("Published tool must resolve to exactly one local implementation, found {local_count}"),
                ));
            }
        }

        let mut validation = ValidationBuilder::new();
        add_tool_issues(&mut validation, issues);
        let configs_by_component = validated_to_anyhow(
            "Tool manifest validation failed",
            validation.build(configs_by_component),
            None,
        )?;

        for (component_name, tool_configs) in configs_by_component {
            components
                .get_mut(&component_name)
                .expect("implementing component must be deployable")
                .tool_deployment_configs = tool_configs;
        }

        let mut seen_initial_files = HashSet::new();
        pending_remote_initial_files.retain(|file| seen_initial_files.insert(file.content_hash));

        Ok((
            RemoteToolDeploymentPlan {
                deployments: remote_tool_deployments,
                diffable_deployments: diffable_remote_tool_deployments,
                pending_initial_files: pending_remote_initial_files,
            },
            published_tools,
            dynamic_environment_bindings,
            dynamic_agent_bindings,
        ))
    }

    async fn materialize_remote_tool_provision(
        &self,
        tool_name: &ToolName,
        provision: &ToolManifestProvisionConfig,
        plugin_grants: &HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>,
    ) -> anyhow::Result<(ToolProvisionConfig, Vec<PendingRemoteInitialFile>)> {
        let installed_by = self.ctx.account_id().await?;
        let plugins = provision
            .plugins
            .iter()
            .enumerate()
            .map(|(index, plugin)| {
                let grant = PluginGrantKey::resolve(
                    plugin_grants,
                    plugin.account.as_deref(),
                    &plugin.name,
                    &plugin.version,
                )?
                    .with_context(|| {
                        format!(
                            "Plugin {}/{} required by remote tool {} is not granted to this environment",
                            plugin.name, plugin.version, tool_name
                        )
                    })?;
                let PluginSpecDto::OplogProcessor(spec) = &grant.plugin.spec;
                Ok(InstalledPlugin {
                    installation_id: Default::default(),
                    installation_name: plugin.installation_name.clone(),
                    environment_plugin_grant_id: grant.id,
                    priority: PluginPriority(index as i32),
                    parameters: plugin.parameters.clone().into_iter().collect(),
                    plugin_registration_id: grant.plugin.id,
                    plugin_name: grant.plugin.name.clone(),
                    plugin_version: grant.plugin.version.clone(),
                    oplog_processor_component_id: Some(spec.component_id),
                    oplog_processor_component_revision: Some(spec.component_revision),
                    installed_by,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let files = provision
            .files
            .iter()
            .map(|file| {
                crate::model::app::InitialComponentFileSource::new(
                    &file.file.source_path,
                    &file.source,
                )
                .map(|source| crate::model::app::InitialComponentFile {
                    source,
                    target: crate::model::app::CanonicalFilePathWithPermissions {
                        path: file.file.target_path.clone(),
                        permissions: file.file.permissions.unwrap_or_default(),
                    },
                })
                .map_err(anyhow::Error::msg)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let loaded_files = IfsFileManager::new(self.ctx.file_download_client().clone())
            .load_initial_files(&files)
            .await?;
        let mut initial_files = Vec::with_capacity(loaded_files.len());
        let mut pending_files = Vec::with_capacity(loaded_files.len());
        for file in loaded_files {
            let content_hash = AgentFileContentHash(diff::Hash::new(file.content_hash));
            let size = file.size;
            initial_files.push(InitialAgentFile {
                content_hash,
                path: AgentFilePath::from_abs_str(file.target.path.as_abs_str())
                    .map_err(anyhow::Error::msg)?,
                permissions: file.target.permissions,
                size,
            });
            pending_files.push(PendingRemoteInitialFile {
                content: file.content,
                content_hash,
                size,
            });
        }

        Ok((
            ToolProvisionConfig {
                config: provision.config.clone(),
                env: provision.env.clone(),
                plugins,
                files: initial_files,
            },
            pending_files,
        ))
    }

    pub async fn materialize_remote_tool_middleware_deployment(
        &self,
        name: ToolMiddlewareName,
        release: ToolMiddlewareReleaseReference,
        provision: &ToolManifestProvisionConfig,
        plugin_grants: &HashMap<PluginGrantKey, EnvironmentPluginGrantWithDetails>,
    ) -> anyhow::Result<(
        RemoteToolMiddlewareDeployment,
        Vec<PendingRemoteInitialFile>,
    )> {
        let tool_name = ToolName::try_from(name.as_str()).map_err(anyhow::Error::msg)?;
        let (provision, pending_files) = self
            .materialize_remote_tool_provision(&tool_name, provision, plugin_grants)
            .await?;
        Ok((
            RemoteToolMiddlewareDeployment {
                name,
                release,
                provision,
            },
            pending_files,
        ))
    }

    pub async fn component_deploy_properties(
        &self,
        component_name: &ComponentName,
    ) -> anyhow::Result<ComponentDeployProperties> {
        let mut app_ctx = self.ctx.app_context_lock_mut().await?;
        let app_ctx = app_ctx.some_or_err_mut()?;
        let (metadata, agents) =
            staging::extract_local_component(app_ctx, component_name, None).await?;
        self.local_component_properties(app_ctx, component_name, metadata, &agents, true)
    }

    fn local_component_properties(
        &self,
        app_ctx: &crate::app::context::ApplicationContext,
        component_name: &ComponentName,
        extracted_metadata: golem_common::model::agent::extraction::ExtractedComponentMetadata,
        resolved_agents: &crate::model::app::Agents,
        deploy: bool,
    ) -> anyhow::Result<ComponentDeployProperties> {
        let agent_types = extracted_metadata.agent_types;
        let tools = extracted_metadata.tools;
        let tool_middlewares = extracted_metadata.tool_middlewares;
        let component = app_ctx.application().component(component_name);
        let installed = app_ctx.installed_components.get(component_name);
        let wasm_path =
            installed.map_or_else(|| component.wasm(), |installed| installed.wasm_path.clone());

        let mut agent_type_configs =
            BTreeMap::<AgentTypeName, AgentTypeManifestProvisionConfig>::new();
        let mut unused_config_by_agent = BTreeMap::<AgentTypeName, Vec<String>>::new();
        let env = |values: &BTreeMap<String, String>| {
            if deploy {
                resolve_env_vars("component", component_name.as_str(), values)
            } else {
                Ok(values.clone())
            }
        };
        let plugins = |values: &[app_raw::PluginInstallation]| {
            if deploy {
                resolve_plugin_parameters("component", component_name.as_str(), values)
            } else {
                Ok(values.to_vec())
            }
        };
        let config = |agent: &AgentTypeName, entries| {
            if deploy {
                resolve_config_values(component_name, agent, entries)
            } else {
                Ok(entries)
            }
        };

        for agent_type in &agent_types {
            let Some(resolved_agent) = resolved_agents.agent(&agent_type.type_name) else {
                continue;
            };

            let unused_paths =
                collect_unused_agent_config_paths(agent_type, resolved_agent.config());
            if !unused_paths.is_empty() {
                unused_config_by_agent.insert(agent_type.type_name.clone(), unused_paths);
            }

            agent_type_configs.insert(
                agent_type.type_name.clone(),
                AgentTypeManifestProvisionConfig {
                    env: env(resolved_agent.env())?,
                    config: config(
                        &agent_type.type_name,
                        materialize_agent_config_entries(agent_type, resolved_agent.config()),
                    )?,
                    initial_card: resolved_agent
                        .initial_card()
                        .map(initial_permission_from_manifest_card)
                        .transpose()
                        .with_context(|| {
                            format!(
                                "Invalid initialCard for component {} and agent {}",
                                component_name.0, agent_type.type_name.0
                            )
                        })?,
                    files: resolved_agent.files().to_vec(),
                    plugins: plugins(resolved_agent.plugins())?,
                },
            );
        }

        if !unused_config_by_agent.is_empty() {
            for (agent_id, unused_keys) in &unused_config_by_agent {
                log_warn_action(
                    "Ignoring unused config keys",
                    format!(
                        "for agent {}: {}",
                        agent_id.0.log_color_highlight(),
                        unused_keys.join(", ")
                    ),
                );
            }

            if !deploy {
                bail!("Cannot pack with unused agent config keys");
            }
            if !self
                .ctx
                .interactive_handler()
                .confirm_ignore_unused_agent_config(&unused_config_by_agent)?
            {
                bail!(NonSuccessfulExit);
            }
        }

        Ok(ComponentDeployProperties {
            wasm_path,
            package_metadata: installed.map(|installed| installed.package_metadata.clone()),
            config_schema: component.config_schema().clone(),
            component_config: config(
                &AgentTypeName("component".to_string()),
                materialize_config_entries(
                    &component.config_schema().declarations,
                    &agent_types,
                    component.config().as_ref(),
                )?,
            )?,
            component_initial_card: component
                .initial_card()
                .map(initial_permission_from_manifest_card)
                .transpose()
                .with_context(|| {
                    format!("Invalid initialCard for component {}", component_name.0)
                })?,
            component_env: env(component.env())?,
            component_files: component.files().clone(),
            component_plugins: plugins(
                &component
                    .plugins()
                    .iter()
                    .map(|plugin| app_raw::PluginInstallation {
                        installation_name: plugin.installation_name.clone(),
                        account: plugin.account.clone(),
                        name: plugin.name.clone(),
                        version: plugin.version.clone(),
                        parameters: plugin.parameters.clone(),
                    })
                    .collect::<Vec<_>>(),
            )?,
            agent_types,
            tools,
            tool_middlewares,
            agent_type_configs,
            tool_deployment_configs: BTreeMap::new(),
            tool_middleware_provision_configs: BTreeMap::new(),
        })
    }

    pub async fn diffable_local_component(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
        properties: &ComponentDeployProperties,
    ) -> anyhow::Result<diff::Component> {
        let component_binary_hash = {
            log_action(
                "Calculating hash",
                format!(
                    "for component {} binary",
                    component_name.as_str().log_color_highlight()
                ),
            );
            let file = std::fs::File::open(&properties.wasm_path)?;
            let mut component_hasher = blake3::Hasher::new();
            component_hasher
                .update_reader(&file)
                .context("Failed to hash component binary")?;
            component_hasher.finalize()
        };

        let plugin_grants = self
            .ctx
            .environment_handler()
            .plugin_grants(environment)
            .await?;

        let ifs_manager = IfsFileManager::new(self.ctx.file_download_client().clone());

        let mut agent_type_provision_configs = BTreeMap::new();
        for (agent_type_name, manifest_config) in &properties.agent_type_configs {
            // Hash files for this agent type
            let resolved_files: Vec<crate::model::app::InitialComponentFile> = manifest_config
                .files
                .iter()
                .map(|f| {
                    staging::resolve_provision_file(f).with_context(|| {
                        format!("Failed to resolve initial file for component {component_name} and agent {agent_type_name}")
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;

            let file_hashes = ifs_manager
                .collect_file_hashes(
                    &format!("{}:{}", component_name.0, agent_type_name.0),
                    &resolved_files,
                )
                .await?;

            let files_by_path = file_hashes
                .into_iter()
                .map(|file_hash| {
                    (
                        file_hash.target.path.to_abs_string(),
                        diff::AgentFile {
                            hash: file_hash.hash.into(),
                            permissions: file_hash.target.permissions,
                        }
                        .into(),
                    )
                })
                .collect();

            let plugins_by_installation_name = manifest_config
                .plugins
                .iter()
                .enumerate()
                .map(|(idx, p)| {
                    let grant = PluginGrantKey::resolve(
                        &plugin_grants,
                        p.account.as_deref(),
                        &p.name,
                        &p.version,
                    )?
                    .ok_or_else(|| {
                        anyhow!(
                            "Plugin {}/{} is not available in this environment. \
                                 Use 'golem plugin list' to see available plugins, \
                                 or grant the plugin to this environment first.",
                            p.name,
                            p.version
                        )
                    })?;
                    Ok((
                        p.installation_name.clone(),
                        diff::PluginInstallation {
                            installation_name: p.installation_name.clone(),
                            priority: idx as i32,
                            name: p.name.clone(),
                            version: p.version.clone(),
                            grant_id: grant.id.0,
                            parameters: p
                                .parameters
                                .iter()
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect(),
                        },
                    ))
                })
                .collect::<anyhow::Result<_>>()?;

            let config = manifest_config
                .config
                .iter()
                .map(|c| (c.path.join("."), c.value.clone()))
                .collect();

            let provision_config = diff::AgentTypeProvisionConfig {
                env: manifest_config.env.clone(),
                config,
                files_by_path,
                plugins_by_installation_name,
                initial_permissions: {
                    let context = initial_permission_recipient_context(
                        environment,
                        component_name,
                        agent_type_name,
                    );
                    let initial_permission = manifest_config.to_initial_permission(&context);
                    diff::AgentTypeInitialPermission {
                        lower_positive: initial_permission.lower_bound.positive,
                        lower_negative: initial_permission.lower_bound.negative,
                        upper_positive: initial_permission.upper_bound.positive,
                        upper_negative: initial_permission.upper_bound.negative,
                    }
                },
            };

            agent_type_provision_configs.insert(agent_type_name.0.clone(), provision_config.into());
        }

        let tools_by_name = properties
            .tools
            .iter()
            .filter_map(|tool| tool.name().map(|name| (name, tool)))
            .collect::<BTreeMap<_, _>>();
        let mut tool_deployment_configs = BTreeMap::new();
        for (tool_name, manifest_config) in &properties.tool_deployment_configs {
            let definition = tools_by_name.get(tool_name.as_str()).ok_or_else(|| {
                anyhow!(
                    "Missing discovered definition for resolved tool {}",
                    tool_name.as_str().log_color_error_highlight()
                )
            })?;
            let resolved_files = manifest_config
                .provision
                .files
                .iter()
                .map(|file| {
                    crate::model::app::InitialComponentFileSource::new(
                        &file.file.source_path,
                        &file.source,
                    )
                    .map_err(|error| {
                        anyhow!(
                            "Failed to resolve source path '{}' for component {} and tool {}: {}",
                            file.file.source_path,
                            component_name.0,
                            tool_name,
                            error
                        )
                    })
                    .map(|source| crate::model::app::InitialComponentFile {
                        source,
                        target: crate::model::app::CanonicalFilePathWithPermissions {
                            path: file.file.target_path.clone(),
                            permissions: file.file.permissions.unwrap_or(
                                golem_common::model::component::AgentFilePermissions::ReadOnly,
                            ),
                        },
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let file_hashes = ifs_manager
                .collect_file_hashes(
                    &format!("{}:tool:{}", component_name.0, tool_name),
                    &resolved_files,
                )
                .await?;
            let files_by_path = file_hashes
                .into_iter()
                .map(|file_hash| {
                    (
                        file_hash.target.path.to_abs_string(),
                        diff::AgentFile {
                            hash: file_hash.hash.into(),
                            permissions: file_hash.target.permissions,
                        }
                        .into(),
                    )
                })
                .collect();
            let plugins_by_installation_name = manifest_config
                .provision
                .plugins
                .iter()
                .enumerate()
                .map(|(index, plugin)| {
                    let grant = PluginGrantKey::resolve(
                        &plugin_grants,
                        plugin.account.as_deref(),
                        &plugin.name,
                        &plugin.version,
                    )?
                        .ok_or_else(|| {
                            anyhow!(
                                "Plugin {}/{} is not available in this environment. Use 'golem plugin list' to see available plugins, or grant the plugin to this environment first.",
                                plugin.name,
                                plugin.version
                            )
                        })?;
                    Ok((
                        plugin.installation_name.clone(),
                        diff::PluginInstallation {
                            installation_name: plugin.installation_name.clone(),
                            priority: index as i32,
                            name: plugin.name.clone(),
                            version: plugin.version.clone(),
                            grant_id: grant.id.0,
                            parameters: plugin.parameters.clone().into_iter().collect(),
                        },
                    ))
                })
                .collect::<anyhow::Result<_>>()?;

            tool_deployment_configs.insert(
                tool_name.as_str().to_string(),
                diff::ToolDeploymentConfig {
                    definition: (*definition).clone(),
                    config: manifest_config.provision.config.clone(),
                    env: manifest_config.provision.env.clone(),
                    files_by_path,
                    plugins_by_installation_name,
                    environment_binding: manifest_config.environment_binding.clone(),
                    component_bindings: manifest_config
                        .component_bindings
                        .iter()
                        .map(|(component_name, binding)| {
                            (component_name.0.clone(), binding.clone())
                        })
                        .collect(),
                    agent_bindings: manifest_config
                        .agent_bindings
                        .iter()
                        .map(|(agent_name, binding)| (agent_name.0.clone(), binding.clone()))
                        .collect(),
                }
                .into(),
            );
        }

        let component_file_hashes = ifs_manager
            .collect_file_hashes(
                &format!("{}:component", component_name.0),
                &properties.component_files,
            )
            .await?;
        let component_files_by_path = component_file_hashes
            .into_iter()
            .map(|file| {
                (
                    file.target.path.to_abs_string(),
                    diff::AgentFile {
                        hash: file.hash.into(),
                        permissions: file.target.permissions,
                    }
                    .into(),
                )
            })
            .collect();
        let component_plugins_by_installation_name = properties
            .component_plugins
            .iter()
            .enumerate()
            .map(|(idx, plugin)| {
                let grant = PluginGrantKey::resolve(
                    &plugin_grants,
                    plugin.account.as_deref(),
                    &plugin.name,
                    &plugin.version,
                )?
                .ok_or_else(|| {
                    anyhow!("Plugin {}/{} is not available", plugin.name, plugin.version)
                })?;
                Ok((
                    plugin.installation_name.clone(),
                    diff::PluginInstallation {
                        installation_name: plugin.installation_name.clone(),
                        priority: idx as i32,
                        name: plugin.name.clone(),
                        version: plugin.version.clone(),
                        grant_id: grant.id.0,
                        parameters: plugin.parameters.clone().into_iter().collect(),
                    },
                ))
            })
            .collect::<anyhow::Result<_>>()?;
        let middleware_by_name = properties
            .tool_middlewares
            .iter()
            .map(|middleware| (middleware.name.as_str(), middleware))
            .collect::<BTreeMap<_, _>>();
        let mut tool_middleware_deployment_configs = BTreeMap::new();
        for (middleware_name, provision) in &properties.tool_middleware_provision_configs {
            let definition = middleware_by_name
                .get(middleware_name.as_str())
                .ok_or_else(|| anyhow!("Missing discovered definition for resolved tool middleware {middleware_name}"))?;
            let resolved_files = provision
                .files
                .iter()
                .map(|file| {
                    crate::model::app::InitialComponentFileSource::new(
                        &file.file.source_path,
                        &file.source,
                    )
                    .map(|source| crate::model::app::InitialComponentFile {
                        source,
                        target: crate::model::app::CanonicalFilePathWithPermissions {
                            path: file.file.target_path.clone(),
                            permissions: file.file.permissions.unwrap_or(
                                golem_common::model::component::AgentFilePermissions::ReadOnly,
                            ),
                        },
                    })
                    .map_err(anyhow::Error::msg)
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let files_by_path = ifs_manager
                .collect_file_hashes(
                    &format!("{}:tool-middleware:{}", component_name.0, middleware_name),
                    &resolved_files,
                )
                .await?
                .into_iter()
                .map(|file| {
                    (
                        file.target.path.to_abs_string(),
                        diff::AgentFile {
                            hash: file.hash.into(),
                            permissions: file.target.permissions,
                        }
                        .into(),
                    )
                })
                .collect();
            let plugins_by_installation_name = provision
                .plugins
                .iter()
                .enumerate()
                .map(|(index, plugin)| {
                    let grant = PluginGrantKey::resolve(
                        &plugin_grants,
                        plugin.account.as_deref(),
                        &plugin.name,
                        &plugin.version,
                    )?
                    .ok_or_else(|| {
                        anyhow!(
                            "Plugin {}/{} is not available in this environment",
                            plugin.name,
                            plugin.version
                        )
                    })?;
                    Ok((
                        plugin.installation_name.clone(),
                        diff::PluginInstallation {
                            installation_name: plugin.installation_name.clone(),
                            priority: index as i32,
                            name: plugin.name.clone(),
                            version: plugin.version.clone(),
                            grant_id: grant.id.0,
                            parameters: plugin.parameters.clone().into_iter().collect(),
                        },
                    ))
                })
                .collect::<anyhow::Result<_>>()?;
            tool_middleware_deployment_configs.insert(
                middleware_name.to_string(),
                diff::ToolMiddlewareDeploymentConfig {
                    definition: (*definition).clone(),
                    config: provision.config.clone(),
                    env: provision.env.clone(),
                    files_by_path,
                    plugins_by_installation_name,
                }
                .into(),
            );
        }

        Ok(diff::Component {
            wasm_hash: component_binary_hash.into(),
            package_metadata: properties.package_metadata.clone(),
            agent_types: properties
                .agent_types
                .iter()
                .map(|agent_type| (agent_type.type_name.0.clone(), agent_type.clone().into()))
                .collect(),
            component_config: diff::ComponentConfig {
                schema: properties.config_schema.clone(),
                initial_permissions: {
                    let context =
                        component_initial_permission_recipient_context(environment, component_name);
                    let permissions = crate::model::component::resolve_component_initial_permission(
                        properties.component_initial_card.clone(),
                        &properties.component_files,
                        &context,
                    );
                    diff::AgentTypeInitialPermission {
                        lower_positive: permissions.lower_bound.positive,
                        lower_negative: permissions.lower_bound.negative,
                        upper_positive: permissions.upper_bound.positive,
                        upper_negative: permissions.upper_bound.negative,
                    }
                },
                config: properties
                    .component_config
                    .iter()
                    .map(|entry| (entry.path.join("."), entry.value.clone()))
                    .collect(),
                env: properties.component_env.clone(),
                files_by_path: component_files_by_path,
                plugins_by_installation_name: component_plugins_by_installation_name,
            }
            .into(),
            agent_type_provision_configs,
            tool_deployment_configs,
            tool_middleware_deployment_configs,
        })
    }

    pub async fn create_staged_component(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
        component_deploy_properties: &ComponentDeployProperties,
    ) -> anyhow::Result<()> {
        log_action(
            "Creating",
            format!("component {}", component_name.0.log_color_highlight()),
        );
        let _indent = LogIndent::new();

        let component_stager = ComponentStager::new(
            self.ctx.clone(),
            component_deploy_properties,
            self.ctx
                .environment_handler()
                .plugin_grants(environment)
                .await?,
            None,
        )?;

        let wasm = component_stager.open_wasm().await?;
        let agent_types: Vec<AgentTypeSchema> = component_stager.agent_types().clone();

        // NOTE: do not drop until the component is created, keeps alive the temp archive
        let files = component_stager.all_files().await?;

        let component = self
            .ctx
            .golem_clients()
            .await?
            .component_upload
            .create_component(
                &environment.environment_id.0,
                &ComponentCreation {
                    component_name: component_name.clone(),
                    package_metadata: component_deploy_properties.package_metadata.clone(),
                    config_schema: component_deploy_properties.config_schema.clone(),
                    component_provision_config: component_stager
                        .component_provision_config(None, environment, component_name)
                        .await?,
                    agent_types,
                    agent_type_provision_configs: component_stager
                        .agent_type_provision_configs(environment, component_name)
                        .await?,
                    tools: component_stager.tools().clone(),
                    tool_deployment_configs: component_stager.tool_deployment_configs().await?,
                    tool_middlewares: component_stager.tool_middlewares().clone(),
                    tool_middleware_provision_configs: component_stager
                        .tool_middleware_provision_configs()
                        .await?,
                },
                wasm,
                OptionFuture::from(files.as_ref().map(|files| files.open_archive()))
                    .await
                    .transpose()?,
            )
            .await
            .map_service_error()?;

        log_action(
            "Created",
            format!(
                "component revision: {} {}",
                component_name.0.log_color_highlight(),
                component.revision.to_string().log_color_highlight()
            ),
        );

        Ok(())
    }

    pub async fn delete_staged_component(
        &self,
        component: &DeploymentPlanComponentEntry,
    ) -> anyhow::Result<()> {
        log_warn_action(
            "Deleting",
            format!("component {}", component.name.0.log_color_highlight()),
        );
        let _indent = LogIndent::new();

        self.ctx
            .golem_clients()
            .await?
            .component
            .delete_component(&component.id.0, component.revision.into())
            .await
            .map_service_error()?;

        log_action(
            "Deleted",
            format!(
                "component revision: {} {}",
                component.name.0.log_color_highlight(),
                component.revision.to_string().log_color_highlight()
            ),
        );

        Ok(())
    }

    pub async fn update_staged_component(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component: &DeploymentPlanComponentEntry,
        component_deploy_properties: &ComponentDeployProperties,
        diff: &diff::DiffForHashOf<diff::Component>,
        allow_incompatible_config: bool,
    ) -> UpdateStagedComponentResult<()> {
        log_action(
            "Updating",
            format!("component {}", component.name.0.log_color_highlight()),
        );
        let _indent = LogIndent::new();

        let component_stager = ComponentStager::new(
            self.ctx.clone(),
            component_deploy_properties,
            self.ctx
                .environment_handler()
                .plugin_grants(environment)
                .await
                .map_err(UpdateStagedComponentError::Other)?,
            Some(diff),
        )
        .map_err(UpdateStagedComponentError::Other)?;

        let wasm = component_stager
            .open_wasm_if_changed()
            .await
            .map_err(UpdateStagedComponentError::Other)?;
        let agent_types = component_stager.agent_types_if_changed().cloned();

        let current_component = self
            .get_component_revision_by_id(&component.id, component.revision)
            .await
            .map_err(UpdateStagedComponentError::Other)?;
        // NOTE: do not drop until the component is created, keeps alive the temp archive
        let changed_files = component_stager
            .changed_files(&current_component.metadata.tool_middlewares)
            .await
            .map_err(UpdateStagedComponentError::Other)?;

        let component = self
            .ctx
            .golem_clients()
            .await
            .map_err(UpdateStagedComponentError::Other)?
            .component_upload
            .update_component(
                &component.id.0,
                &ComponentUpdate {
                    current_revision: component.revision,
                    package_metadata: wasm
                        .as_ref()
                        .and(component_deploy_properties.package_metadata.clone()),
                    config_schema: component_stager
                        .component_config_changed()
                        .then(|| component_deploy_properties.config_schema.clone()),
                    component_provision_config: if component_stager.component_config_changed() {
                        Some(
                            component_stager
                                .component_provision_config(
                                    Some(&changed_files),
                                    environment,
                                    &component.name,
                                )
                                .await
                                .map_err(UpdateStagedComponentError::Other)?,
                        )
                    } else {
                        None
                    },
                    agent_types,
                    agent_type_provision_config_updates: component_stager
                        .agent_type_provision_config_updates(
                            environment,
                            &component.name,
                            &changed_files,
                        )
                        .await
                        .map_err(UpdateStagedComponentError::Other)?,
                    tools: component_stager.tools_if_changed().cloned(),
                    tool_deployment_config_updates: component_stager
                        .tool_deployment_config_updates_if_changed(&changed_files)
                        .await
                        .map_err(UpdateStagedComponentError::Other)?,
                    tool_middlewares: component_stager.tool_middlewares_if_changed().cloned(),
                    tool_middleware_provision_config_updates: component_stager
                        .tool_middleware_provision_config_updates_if_changed(
                            &changed_files,
                            &current_component.metadata.tool_middlewares,
                        )
                        .await
                        .map_err(UpdateStagedComponentError::Other)?,
                    allow_incompatible_config,
                },
                wasm,
                changed_files
                    .open_archive()
                    .await
                    .map_err(UpdateStagedComponentError::Other)?,
            )
            .await
            .map_err(|err| UpdateStagedComponentError::Service(err.into()))?;

        log_action(
            "Created",
            format!(
                "component revision: {} {}",
                component.component_name.0.log_color_highlight(),
                component.revision.to_string().log_color_highlight()
            ),
        );

        Ok(())
    }

    pub async fn get_current_deployed_server_component_by_name(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        component_name: &ComponentName,
    ) -> anyhow::Result<Option<ComponentDto>> {
        environment
            .with_current_deployment_revision_or_default_warn(
                |current_deployment_revision| async move {
                    Ok(self
                        .ctx
                        .golem_clients()
                        .await?
                        .component
                        .get_deployment_component(
                            &environment.environment_id.0,
                            current_deployment_revision.get(),
                            component_name.0.as_str(),
                        )
                        .await
                        .map_service_error_not_found_as_opt()?)
                },
            )
            .await
    }

    pub async fn get_component_revision_by_id(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<ComponentDto> {
        self.ctx
            .caches()
            .component_revision
            .get_or_insert_simple(&(*component_id, revision), {
                let ctx = self.ctx.clone();
                async move || {
                    ctx.golem_clients()
                        .await?
                        .component
                        .get_component_revision(&component_id.0, revision.into())
                        .await
                        .map_service_error()
                        .map_err(|err| Arc::new(err.into()))
                }
            })
            .await
            .map_err(|err| anyhow!(err))
    }
}

/// The agent-type bindings of a native tool of the server. An agent type gets the binding that
/// the manifest gives it. When the manifest also gives the tool an environment binding
/// (`manifest_environment_binding`, with its place in the manifest), each agent type gets that
/// binding: as it is, or combined with its own.
fn native_tool_agent_bindings(
    issues: &mut Vec<ToolValidationIssue>,
    native_tool: &golem_common::model::deployment::DeploymentPlanAmbientToolEntry,
    manifest_environment_binding: Option<(&ToolBindingInput, &str)>,
    agents: impl IntoIterator<
        Item = (
            AgentTypeName,
            Option<(ToolBindingState, std::path::PathBuf)>,
        ),
    >,
) -> BTreeMap<AgentTypeName, ToolBindingInput> {
    let mut bindings = BTreeMap::new();
    for (agent_name, own) in agents {
        let own = own.and_then(|(state, source)| {
            let binding = resolve_tool_binding_input(
                issues,
                &native_tool.name,
                &native_tool.definition,
                &native_tool.owner_account_email,
                &state,
                "agents.tools",
                Some(&agent_name),
                Some(&source),
            )?;
            validate_effective_tool_binding(
                issues,
                &native_tool.name,
                Some(&native_tool.environment_binding),
                None,
                &binding,
                false,
                &agent_name,
                &source,
            );
            if let Some((environment, path)) = manifest_environment_binding {
                validate_effective_tool_binding(
                    issues,
                    &native_tool.name,
                    Some(environment),
                    Some(path),
                    &binding,
                    !state.secret_keys_revealable.is_empty(),
                    &agent_name,
                    &source,
                );
            }
            Some(binding)
        });
        let binding = match manifest_environment_binding {
            Some((environment, _)) => Some(environment_binding_through_owner(environment, own)),
            None => own,
        };
        if let Some(binding) = binding {
            bindings.insert(agent_name, binding);
        }
    }
    bindings
}

/// The binding of one agent type or component for a native tool of the server, when the
/// manifest gives the tool an environment binding. The server keeps its own environment binding
/// for a native tool, so the environment binding of the manifest goes to each owner: as it is,
/// or combined with the binding of the owner in the way that a deployment combines the two.
fn environment_binding_through_owner(
    environment: &ToolBindingInput,
    owner: Option<ToolBindingInput>,
) -> ToolBindingInput {
    let Some(owner) = owner else {
        return environment.clone();
    };
    let (effective, _) =
        golem_common::model::diff::effective_tool_binding(Some(environment), Some(&owner))
            .expect("two bindings give an effective binding");
    let middleware = (environment.middleware.is_some() || owner.middleware.is_some()).then(|| {
        golem_common::model::tool_middleware::compile::effective_installations(
            Some(environment),
            Some(&owner),
        )
    });
    ToolBindingInput {
        version: owner.version.or_else(|| environment.version.clone()),
        parameters: effective.parameters,
        account: owner.account.or_else(|| environment.account.clone()),
        config_keys_readable: effective.config_keys_readable,
        secret_keys_readable: effective.secret_keys_readable,
        secret_keys_revealable: effective.secret_keys_revealable,
        filesystem_access: effective.filesystem_access,
        middleware,
        middleware_merge_mode: owner.middleware_merge_mode,
    }
}

fn validate_tool_binding_references<'a>(
    issues: &mut Vec<ToolValidationIssue>,
    names: impl IntoIterator<Item = &'a String>,
    field_prefix: &str,
    agent_name: Option<&AgentTypeName>,
    source: Option<&std::path::Path>,
    implementations: &BTreeMap<ToolName, Vec<DiscoveredToolImplementation>>,
    ambient_names: &BTreeSet<ToolName>,
    allow_dynamic_tools: bool,
) {
    for raw_name in names {
        let field_path = format!("{field_prefix}.{raw_name}");
        let path = match agent_name {
            Some(agent_name) => ToolEntityPath::agent(agent_name, field_path),
            None => ToolEntityPath::tool(raw_name, field_path),
        };
        if raw_name == "middleware" {
            issues.push(ToolValidationIssue::error(
                ToolValidationPhase::BindingReferences,
                ToolValidationCode::ReservedMiddleware,
                path,
                source.map(std::path::Path::to_path_buf),
                "Tool name `middleware` is reserved for tool middleware declarations and cannot be bound as a tool",
            ));
            continue;
        }
        match ToolName::try_from(raw_name.as_str()) {
            Ok(tool_name)
                if implementations.contains_key(&tool_name)
                    || ambient_names.contains(&tool_name) => {}
            Ok(_) if allow_dynamic_tools => issues.push(ToolValidationIssue::warning(
                ToolValidationPhase::BindingReferences,
                ToolValidationCode::UnknownToolReference,
                path,
                source.map(std::path::Path::to_path_buf),
                "Binding references a tool that is not currently discoverable; retaining it for an MCP import",
            )),
            Ok(_) => issues.push(ToolValidationIssue::error(
                ToolValidationPhase::BindingReferences,
                ToolValidationCode::UnknownToolReference,
                path,
                source.map(std::path::Path::to_path_buf),
                "Binding references a tool that is not implemented by this application",
            )),
            Err(message) => issues.push(ToolValidationIssue::error(
                ToolValidationPhase::BindingReferences,
                ToolValidationCode::InvalidName,
                path,
                source.map(std::path::Path::to_path_buf),
                message,
            )),
        }
    }
}

fn resolve_dynamic_tool_binding_input(
    issues: &mut Vec<ToolValidationIssue>,
    tool_name: &ToolName,
    state: &ToolBindingState,
    field_prefix: &str,
    agent_name: Option<&AgentTypeName>,
    source: Option<&std::path::Path>,
) -> ToolBindingInput {
    let entity_path = |field: &str| {
        let field_path = format!("{field_prefix}.{tool_name}.{field}");
        match agent_name {
            Some(agent_name) => ToolEntityPath::agent(agent_name, field_path),
            None => ToolEntityPath::tool(tool_name, field_path),
        }
    };
    let readable = resolve_secret_scope(
        issues,
        &state.secret_keys_readable,
        entity_path("secretKeysReadable"),
        source,
    );
    let config_keys_readable = resolve_config_scope(
        issues,
        &state.config_keys_readable,
        entity_path("configKeysReadable"),
        source,
    );
    let requested_revealable = resolve_secret_scope(
        issues,
        &state.secret_keys_revealable,
        entity_path("secretKeysRevealable"),
        source,
    );
    let revealable = requested_revealable.intersection(&readable);
    if revealable != requested_revealable {
        issues.push(ToolValidationIssue::warning(
            ToolValidationPhase::BindingSemantics,
            ToolValidationCode::RevealableScopeNarrowed,
            entity_path("secretKeysRevealable"),
            source.map(std::path::Path::to_path_buf),
            "Revealable secret keys outside the readable scope were dropped",
        ));
    }
    ToolBindingInput {
        version: None,
        parameters: NormalizedJsonValue::new(serde_json::json!({})),
        account: None,
        config_keys_readable,
        secret_keys_readable: readable,
        secret_keys_revealable: revealable,
        filesystem_access: state.filesystem_access,
        middleware: match state.middleware_installations() {
            Ok(middleware) => middleware,
            Err(message) => {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::BindingSemantics,
                    ToolValidationCode::InvalidParameters,
                    entity_path("middleware"),
                    source.map(std::path::Path::to_path_buf),
                    message,
                ));
                None
            }
        },
        middleware_merge_mode: agent_name.and(state.middleware_merge_mode),
    }
}

fn resolve_tool_binding_input(
    issues: &mut Vec<ToolValidationIssue>,
    tool_name: &ToolName,
    definition: &Tool,
    owner: &AccountEmail,
    state: &ToolBindingState,
    field_prefix: &str,
    agent_name: Option<&AgentTypeName>,
    source: Option<&std::path::Path>,
) -> Option<ToolBindingInput> {
    let entity_path = |field: &str| {
        let field_path = format!("{field_prefix}.{tool_name}.{field}");
        match agent_name {
            Some(agent_name) => ToolEntityPath::agent(agent_name, field_path),
            None => ToolEntityPath::tool(tool_name, field_path),
        }
    };

    if let Some(version) = &state.version
        && version != &definition.version
    {
        issues.push(ToolValidationIssue::error(
            ToolValidationPhase::LocalResolution,
            ToolValidationCode::VersionMismatch,
            entity_path("version"),
            source.map(std::path::Path::to_path_buf),
            format!(
                "Binding version '{version}' does not match local tool version '{}'",
                definition.version
            ),
        ));
    }

    let account = state.account.as_ref().map(AccountEmail::new);
    if let Some(account) = &account
        && account != owner
    {
        issues.push(ToolValidationIssue::error(
            ToolValidationPhase::LocalResolution,
            ToolValidationCode::AccountMismatch,
            entity_path("account"),
            source.map(std::path::Path::to_path_buf),
            format!(
                "Binding account '{}' does not match the local component owner '{}'",
                account, owner
            ),
        ));
    }

    let raw_parameters = serde_json::Value::Object(
        state
            .parameters
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    let renderer = crate::command_handler::template::EnvVarRenderer::new();
    let parameters = match renderer.render_json_value(&raw_parameters) {
        Ok(parameters) => parameters,
        Err(error) => {
            issues.push(ToolValidationIssue::error(
                ToolValidationPhase::BindingSemantics,
                ToolValidationCode::InvalidParameters,
                entity_path("parameters"),
                source.map(std::path::Path::to_path_buf),
                format!("Failed to resolve tool parameters: {error}"),
            ));
            raw_parameters
        }
    };

    let readable = resolve_secret_scope(
        issues,
        &state.secret_keys_readable,
        entity_path("secretKeysReadable"),
        source,
    );
    let config_keys_readable = resolve_config_scope(
        issues,
        &state.config_keys_readable,
        entity_path("configKeysReadable"),
        source,
    );
    let requested_revealable = resolve_secret_scope(
        issues,
        &state.secret_keys_revealable,
        entity_path("secretKeysRevealable"),
        source,
    );
    let revealable = requested_revealable.intersection(&readable);
    if revealable != requested_revealable {
        issues.push(ToolValidationIssue::warning(
            ToolValidationPhase::BindingSemantics,
            ToolValidationCode::RevealableScopeNarrowed,
            entity_path("secretKeysRevealable"),
            source.map(std::path::Path::to_path_buf),
            "Revealable secret keys outside the readable scope were dropped",
        ));
    }

    Some(ToolBindingInput {
        version: Some(definition.version.clone()),
        parameters: NormalizedJsonValue::new(parameters),
        account: Some(account.unwrap_or_else(|| owner.clone())),
        config_keys_readable,
        secret_keys_readable: readable,
        secret_keys_revealable: revealable,
        filesystem_access: state.filesystem_access,
        middleware: match state.middleware_installations() {
            Ok(middleware) => middleware,
            Err(message) => {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::BindingSemantics,
                    ToolValidationCode::InvalidParameters,
                    entity_path("middleware"),
                    source.map(std::path::Path::to_path_buf),
                    message,
                ));
                None
            }
        },
        middleware_merge_mode: agent_name.and(state.middleware_merge_mode),
    })
}

fn validate_effective_tool_binding(
    issues: &mut Vec<ToolValidationIssue>,
    tool_name: &ToolName,
    environment: Option<&ToolBindingInput>,
    environment_binding_path: Option<&str>,
    agent: &ToolBindingInput,
    agent_lists_revealable_secrets: bool,
    agent_name: &AgentTypeName,
    source: &std::path::Path,
) {
    let Some(environment) = environment else {
        return;
    };

    if let Some(environment_binding_path) = environment_binding_path {
        use golem_common::model::tool::ConfigKeyScope;
        let mut outside = Vec::new();
        if let (ConfigKeyScope::Keys(allowed), ConfigKeyScope::Keys(listed)) = (
            &environment.config_keys_readable,
            &agent.config_keys_readable,
        ) {
            outside.push((
                "configKeysReadable",
                listed
                    .difference(allowed)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            ));
        }
        for (field, allowed, listed) in [
            (
                "secretKeysReadable",
                &environment.secret_keys_readable,
                &agent.secret_keys_readable,
            ),
            (
                "secretKeysRevealable",
                &environment.secret_keys_revealable,
                &agent.secret_keys_revealable,
            ),
        ] {
            // A binding that lists no revealable secrets gets its readable scope as the
            // revealable scope, so that copy is not something the manifest asked for.
            if field == "secretKeysRevealable" && !agent_lists_revealable_secrets {
                continue;
            }
            if let (SecretKeyScope::Keys(allowed), SecretKeyScope::Keys(listed)) = (allowed, listed)
            {
                outside.push((
                    field,
                    listed
                        .difference(allowed)
                        .map(ToString::to_string)
                        .collect(),
                ));
            }
        }
        for (field, keys) in outside {
            if keys.is_empty() {
                continue;
            }
            issues.push(ToolValidationIssue::warning(
                ToolValidationPhase::BindingSemantics,
                ToolValidationCode::ScopeOutsideEnvironment,
                ToolEntityPath::agent(agent_name, format!("tools.{tool_name}.{field}")),
                Some(source.to_path_buf()),
                format!(
                    "The tool does not get these keys, because {environment_binding_path}.{field} does not allow them: {}. Add them there first; a binding under an agent type can only narrow the environment binding",
                    keys.join(", ")
                ),
            ));
        }
        if environment.filesystem_access == golem_common::model::tool::ToolFilesystemAccess::Denied
            && agent.filesystem_access == golem_common::model::tool::ToolFilesystemAccess::Allowed
        {
            issues.push(ToolValidationIssue::warning(
                ToolValidationPhase::BindingSemantics,
                ToolValidationCode::ScopeOutsideEnvironment,
                ToolEntityPath::agent(agent_name, format!("tools.{tool_name}.filesystemAccess")),
                Some(source.to_path_buf()),
                format!(
                    "The tool does not get the agent's files, because {environment_binding_path}.filesystemAccess is denied. Allow them there first; a binding under an agent type can only narrow the environment binding"
                ),
            ));
        }
    }

    let readable = environment
        .secret_keys_readable
        .intersection(&agent.secret_keys_readable);
    let requested_revealable = environment
        .secret_keys_revealable
        .intersection(&agent.secret_keys_revealable);
    if requested_revealable.intersection(&readable) != requested_revealable {
        issues.push(ToolValidationIssue::warning(
            ToolValidationPhase::BindingSemantics,
            ToolValidationCode::RevealableScopeNarrowed,
            ToolEntityPath::agent(
                agent_name,
                format!("tools.{tool_name}.secretKeysRevealable"),
            ),
            Some(source.to_path_buf()),
            "Effective revealable secret keys outside the environment-and-agent readable scope were dropped",
        ));
    }
}

fn effective_remote_tool_bindings(
    agent_components: &BTreeMap<AgentTypeName, ComponentName>,
    environment: Option<&ToolBindingInput>,
    agents: &BTreeMap<AgentTypeName, ToolBindingInput>,
) -> BTreeMap<AgentTypeName, diff::EffectiveToolBinding> {
    agent_components
        .keys()
        .filter_map(|agent_name| {
            let agent = agents.get(agent_name);
            diff::effective_tool_binding(environment, agent)
                .map(|(binding, _)| (agent_name.clone(), binding))
        })
        .collect()
}

fn resolve_secret_scope(
    issues: &mut Vec<ToolValidationIssue>,
    layers: &[app_raw::ManifestSecretKeyScope],
    path: ToolEntityPath,
    source: Option<&std::path::Path>,
) -> SecretKeyScope {
    layers.iter().fold(SecretKeyScope::All, |resolved, layer| {
        let next = match layer {
            app_raw::ManifestSecretKeyScope::All(value) if value == "*" => SecretKeyScope::All,
            app_raw::ManifestSecretKeyScope::All(value) => {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::BindingSemantics,
                    ToolValidationCode::InvalidSecretScope,
                    path.clone(),
                    source.map(std::path::Path::to_path_buf),
                    format!("Expected '*' or a list of secret paths, found '{value}'"),
                ));
                SecretKeyScope::All
            }
            app_raw::ManifestSecretKeyScope::Keys(paths) => {
                let mut canonical_paths = BTreeSet::new();
                for raw_path in paths {
                    if raw_path == "*" {
                        issues.push(ToolValidationIssue::error(
                            ToolValidationPhase::BindingSemantics,
                            ToolValidationCode::InvalidSecretScope,
                            path.clone(),
                            source.map(std::path::Path::to_path_buf),
                            "'*' must be used as the whole secret scope, not as a list entry",
                        ));
                        continue;
                    }
                    match crate::args::parse_agent_config_path(raw_path) {
                        Ok(segments) => {
                            canonical_paths.insert(
                                CanonicalAgentSecretPath::from_path_in_unknown_casing(&segments),
                            );
                        }
                        Err(error) => issues.push(ToolValidationIssue::error(
                            ToolValidationPhase::BindingSemantics,
                            ToolValidationCode::InvalidSecretScope,
                            path.clone(),
                            source.map(std::path::Path::to_path_buf),
                            format!("Invalid secret path '{raw_path}': {error}"),
                        )),
                    }
                }
                SecretKeyScope::Keys(canonical_paths)
            }
        };
        resolved.intersection(&next)
    })
}

fn resolve_config_scope(
    issues: &mut Vec<ToolValidationIssue>,
    layers: &[app_raw::ManifestConfigKeyScope],
    path: ToolEntityPath,
    source: Option<&std::path::Path>,
) -> golem_common::model::tool::ConfigKeyScope {
    use golem_common::model::tool::ConfigKeyScope;
    layers.iter().fold(ConfigKeyScope::All, |resolved, layer| {
        let next = match layer {
            app_raw::ManifestConfigKeyScope::All(value) if value == "*" => ConfigKeyScope::All,
            app_raw::ManifestConfigKeyScope::All(value) => {
                issues.push(ToolValidationIssue::error(
                    ToolValidationPhase::BindingSemantics,
                    ToolValidationCode::InvalidConfigScope,
                    path.clone(),
                    source.map(std::path::Path::to_path_buf),
                    format!("Expected '*' or a list of config paths, found '{value}'"),
                ));
                ConfigKeyScope::All
            }
            app_raw::ManifestConfigKeyScope::Keys(paths) => {
                let mut canonical_paths = BTreeSet::new();
                for raw_path in paths {
                    if raw_path == "*" {
                        issues.push(ToolValidationIssue::error(
                            ToolValidationPhase::BindingSemantics,
                            ToolValidationCode::InvalidConfigScope,
                            path.clone(),
                            source.map(std::path::Path::to_path_buf),
                            "'*' must be used as the whole config scope, not as a list entry",
                        ));
                        continue;
                    }
                    match crate::args::parse_agent_config_path(raw_path) {
                        Ok(segments) => canonical_paths.insert(
                            CanonicalAgentConfigPath::from_path_in_unknown_casing(&segments),
                        ),
                        Err(error) => {
                            issues.push(ToolValidationIssue::error(
                                ToolValidationPhase::BindingSemantics,
                                ToolValidationCode::InvalidConfigScope,
                                path.clone(),
                                source.map(std::path::Path::to_path_buf),
                                format!("Invalid config path '{raw_path}': {error}"),
                            ));
                            false
                        }
                    };
                }
                ConfigKeyScope::Keys(canonical_paths)
            }
        };
        resolved.intersection(&next)
    })
}

fn resolve_json_value(
    subject_kind: &'static str,
    subject_name: &str,
    value_kind: &str,
    value: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    crate::command_handler::template::EnvVarRenderer::new()
        .render_json_value(&value)
        .with_context(|| {
            format!(
                "Failed to prepare {value_kind} for {subject_kind} {}",
                subject_name.log_color_highlight()
            )
        })
}

fn resolve_env_vars(
    subject_kind: &'static str,
    subject_name: &str,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<BTreeMap<String, String>> {
    let renderer = crate::command_handler::template::EnvVarRenderer::new();

    let mut resolved_env = BTreeMap::new();
    let mut validation = ValidationBuilder::new();
    validation.with_context(
        vec![(subject_kind, subject_name.to_string())],
        |validation| {
            for key in env.keys().sorted() {
                let value = env.get(key).unwrap();
                match renderer.render_str(value) {
                    Ok(resolved_value) => {
                        resolved_env.insert(key.clone(), resolved_value);
                    }
                    Err(err) => {
                        let missing_env_vars = renderer.missing_env_vars(value, &err);
                        let error_message = if missing_env_vars.is_empty() {
                            format!(
                                "Failed to substitute environment variable(s) for {}",
                                key.log_color_highlight()
                            )
                        } else {
                            format!(
                                "Failed to substitute environment variable(s) ({}) for {}",
                                missing_env_vars
                                    .iter()
                                    .map(|key| key.log_color_highlight())
                                    .join(", "),
                                key.log_color_highlight()
                            )
                        };
                        let mut context = vec![
                            ("key", key.to_string()),
                            ("template", value.to_string()),
                            (
                                "error",
                                err.to_string().log_color_error_highlight().to_string(),
                            ),
                        ];
                        if !missing_env_vars.is_empty() {
                            context.push(("missing", missing_env_vars.join(", ")));
                        }
                        validation.with_context(context, |validation| {
                            validation.add_error(error_message)
                        });
                    }
                };
            }
        },
    );

    validated_to_anyhow(
        &format!(
            "Failed to prepare environment variables for {subject_kind}: {}",
            subject_name.log_color_highlight()
        ),
        validation.build(resolved_env),
        None,
    )
}

fn inject_local_metrics_plugin(
    configs: &mut BTreeMap<AgentTypeName, AgentTypeManifestProvisionConfig>,
    capability: &LocalObservabilityCapability,
    endpoint: &str,
    environment_id: uuid::Uuid,
) {
    for config in configs.values_mut() {
        if config
            .plugins
            .iter()
            .any(|plugin| plugin.name == capability.exporter_name)
        {
            continue;
        }
        config.plugins.push(app_raw::PluginInstallation {
            account: None,
            installation_name: capability.exporter_name.clone(),
            name: capability.exporter_name.clone(),
            version: capability.exporter_version.clone(),
            parameters: HashMap::from([
                ("endpoint".to_string(), endpoint.to_string()),
                ("signals".to_string(), "metrics".to_string()),
                (
                    "headers".to_string(),
                    format!(
                        "Authorization=Bearer {},x-golem-environment-id={environment_id}",
                        golem_client::LOCAL_WELL_KNOWN_TOKEN
                    ),
                ),
            ]),
        });
    }
}

fn resolve_plugin_parameters(
    subject_kind: &'static str,
    subject_name: &str,
    plugins: &[app_raw::PluginInstallation],
) -> anyhow::Result<Vec<app_raw::PluginInstallation>> {
    let renderer = crate::command_handler::template::EnvVarRenderer::new();

    let mut resolved_plugins = Vec::with_capacity(plugins.len());
    let mut installation_names = HashSet::new();
    let mut validation = ValidationBuilder::new();
    validation.with_context(
        vec![(subject_kind, subject_name.to_string())],
        |validation| {
            for plugin in plugins {
                if plugin.installation_name.trim().is_empty()
                    || !installation_names.insert(&plugin.installation_name)
                {
                    validation.add_error(format!(
                        "Missing or duplicate plugin installation name {:?}",
                        plugin.installation_name
                    ));
                    continue;
                }
                validation.with_context(
                    vec![
                        ("plugin", plugin.name.clone()),
                        ("version", plugin.version.clone()),
                    ],
                    |validation| {
                        let mut resolved_parameters = HashMap::with_capacity(plugin.parameters.len());
                        for key in plugin.parameters.keys().sorted() {
                            let value = plugin.parameters.get(key).unwrap();
                            match renderer.render_str(value) {
                                Ok(resolved_value) => {
                                    resolved_parameters.insert(key.clone(), resolved_value);
                                }
                                Err(err) => {
                                    let missing_env_vars = renderer.missing_env_vars(value, &err);
                                    let error_message = if missing_env_vars.is_empty() {
                                        format!(
                                            "Failed to substitute environment variable(s) for plugin parameter {}",
                                            key.log_color_highlight()
                                        )
                                    } else {
                                        format!(
                                            "Failed to substitute environment variable(s) ({}) for plugin parameter {}",
                                            missing_env_vars
                                                .iter()
                                                .map(|key| key.log_color_highlight())
                                                .join(", "),
                                            key.log_color_highlight()
                                        )
                                    };
                                    let mut context = vec![
                                        ("key", key.to_string()),
                                        ("template", value.to_string()),
                                        (
                                            "error",
                                            err.to_string()
                                                .log_color_error_highlight()
                                                .to_string(),
                                        ),
                                    ];
                                    if !missing_env_vars.is_empty() {
                                        context.push(("missing", missing_env_vars.join(", ")));
                                    }
                                    validation.with_context(context, |validation| {
                                        validation.add_error(error_message)
                                    });
                                }
                            }
                        }
                        resolved_plugins.push(app_raw::PluginInstallation {
                            installation_name: plugin.installation_name.clone(),
                            account: plugin.account.clone(),
                            name: plugin.name.clone(),
                            version: plugin.version.clone(),
                            parameters: resolved_parameters,
                        });
                    },
                );
            }
        },
    );

    validated_to_anyhow(
        &format!(
            "Failed to prepare plugin parameters for {subject_kind}: {}",
            subject_name.log_color_highlight()
        ),
        validation.build(resolved_plugins),
        None,
    )
}

fn resolve_config_values(
    component_name: &ComponentName,
    agent_type_name: &AgentTypeName,
    entries: Vec<AgentConfigEntryDto>,
) -> anyhow::Result<Vec<AgentConfigEntryDto>> {
    let renderer = crate::command_handler::template::EnvVarRenderer::new();

    let mut resolved_entries = Vec::with_capacity(entries.len());
    let mut validation = ValidationBuilder::new();
    validation.with_context(
        vec![
            ("component", component_name.to_string()),
            ("agentType", agent_type_name.0.clone()),
        ],
        |validation| {
            for entry in entries {
                let raw_value: serde_json::Value = entry.value.clone().into();
                match renderer.render_json_value(&raw_value) {
                    Ok(resolved_value) => {
                        resolved_entries.push(AgentConfigEntryDto {
                            path: entry.path,
                            value: resolved_value.into(),
                        });
                    }
                    Err(err) => {
                        let template = raw_value.to_string();
                        let missing_env_vars = renderer.missing_env_vars(&template, &err);
                        let path = entry.path.join(".");
                        let error_message = if missing_env_vars.is_empty() {
                            format!(
                                "Failed to substitute environment variable(s) for config {}",
                                path.log_color_highlight()
                            )
                        } else {
                            format!(
                                "Failed to substitute environment variable(s) ({}) for config {}",
                                missing_env_vars
                                    .iter()
                                    .map(|key| key.log_color_highlight())
                                    .join(", "),
                                path.log_color_highlight()
                            )
                        };
                        let mut context = vec![
                            ("path", path),
                            ("template", template),
                            (
                                "error",
                                err.to_string().log_color_error_highlight().to_string(),
                            ),
                        ];
                        if !missing_env_vars.is_empty() {
                            context.push(("missing", missing_env_vars.join(", ")));
                        }
                        validation.with_context(context, |validation| {
                            validation.add_error(error_message)
                        });
                    }
                }
            }
        },
    );

    validated_to_anyhow(
        &format!(
            "Failed to prepare config values for component: {}",
            component_name.as_str().log_color_highlight()
        ),
        validation.build(resolved_entries),
        None,
    )
}

fn materialize_agent_config_entries(
    agent_type: &AgentTypeSchema,
    config_root: Option<&serde_json::Value>,
) -> Vec<AgentConfigEntryDto> {
    let Some(config_root) = config_root else {
        return vec![];
    };

    project_local_config_entries(&agent_type.config, config_root)
}

fn materialize_config_entries(
    declarations: &[golem_common::schema::agent::AgentConfigDeclarationSchema],
    agent_types: &[AgentTypeSchema],
    config_root: Option<&serde_json::Value>,
) -> anyhow::Result<Vec<AgentConfigEntryDto>> {
    let Some(config_root) = config_root else {
        return Ok(vec![]);
    };

    let agent_local_paths = agent_types
        .iter()
        .flat_map(|agent| &agent.config)
        .filter(|declaration| declaration.source == AgentConfigSource::Local)
        .map(|declaration| &declaration.path)
        .collect::<Vec<_>>();
    validate_component_config(config_root, declarations, &agent_local_paths)?;

    Ok(project_local_config_entries(declarations, config_root))
}

fn validate_component_config(
    config_root: &serde_json::Value,
    declarations: &[golem_common::schema::agent::AgentConfigDeclarationSchema],
    agent_local_paths: &[&Vec<String>],
) -> anyhow::Result<()> {
    if !config_root.is_object() {
        bail!("Component config must be an object");
    }
    let undeclared = collect_unused_leaf_paths(config_root, |path| {
        declarations
            .iter()
            .any(|declaration| path.starts_with(&declaration.path))
            || agent_local_paths
                .iter()
                .any(|declaration| path.starts_with(declaration))
    });
    if !undeclared.is_empty() {
        bail!(
            "Component config contains paths with no local declaration: {}",
            undeclared.iter().map(|path| path.join(".")).join(", ")
        );
    };

    let locally_supplied_secrets = declarations
        .iter()
        .filter(|declaration| declaration.source == AgentConfigSource::Secret)
        .filter(|declaration| value_at_path(config_root, &declaration.path).is_some())
        .filter(|declaration| !agent_local_paths.contains(&&declaration.path))
        .map(|declaration| declaration.path.join("."))
        .collect::<Vec<_>>();
    if !locally_supplied_secrets.is_empty() {
        bail!(
            "Component config supplies values for secret declarations: {}",
            locally_supplied_secrets.join(", ")
        );
    }
    Ok(())
}

fn project_local_config_entries(
    declarations: &[golem_common::schema::agent::AgentConfigDeclarationSchema],
    config_root: &serde_json::Value,
) -> Vec<AgentConfigEntryDto> {
    declarations
        .iter()
        .filter(|decl| decl.source == AgentConfigSource::Local)
        .filter_map(|decl| {
            value_at_path(config_root, &decl.path).map(|value| AgentConfigEntryDto {
                path: decl.path.clone(),
                value: value.clone().into(),
            })
        })
        .collect()
}

fn collect_unused_agent_config_paths(
    agent_type: &AgentTypeSchema,
    config_root: Option<&serde_json::Value>,
) -> Vec<String> {
    let Some(config_root) = config_root else {
        return vec![];
    };

    let declared_paths = agent_type
        .config
        .iter()
        .filter(|decl| decl.source == AgentConfigSource::Local)
        .map(|decl| decl.path.clone())
        .collect::<BTreeSet<_>>();

    let mut unused = collect_unused_leaf_paths(config_root, |path| {
        declared_paths
            .iter()
            .any(|declared_path| path.starts_with(declared_path))
    })
    .into_iter()
    .map(|path| path.join("."))
    .collect::<Vec<_>>();
    unused.sort();
    unused
}

/// Warns about each agent type whose explicit initial card does not let the agent read one of the
/// [`AGENT_IDENTITY_ENV_VARS`](crate::model::component::AGENT_IDENTITY_ENV_VARS). The card
/// replaces the default card, and the Golem SDKs make the agent fail without those reads.
fn warn_about_initial_cards_without_identity_read(
    environment: &ResolvedEnvironmentIdentity,
    component_name: &ComponentName,
    properties: &ComponentDeployProperties,
) {
    for agent_type in &properties.agent_types {
        let Some(config) = properties.agent_type_configs.get(&agent_type.type_name) else {
            continue;
        };
        if config.initial_card.is_none() || !agent_type_reads_identity_from_env(agent_type) {
            continue;
        }
        let context = initial_permission_recipient_context(
            environment,
            component_name,
            &agent_type.type_name,
        );
        let unreadable =
            unreadable_agent_identity_env_vars(&config.to_initial_permission(&context), &context);
        if !unreadable.is_empty() {
            log_warn_action(
                "Agent type",
                format!(
                    "{}: {}",
                    agent_type.type_name.0.log_color_highlight(),
                    identity_read_warning(&unreadable)
                ),
            );
        }
    }
}

fn identity_read_warning(unreadable: &[&str]) -> String {
    let grants = unreadable
        .iter()
        .map(|var| own_env_var_read_grant(var))
        .collect::<Vec<_>>();
    format!(
        "the initialCard does not allow the agent to read {}, which the Golem SDKs need, so the \
         agent fails at its first call, at snapshot load or when it binds a client to itself. Grant \
         {} in the card, and do not exclude {} in the upper bound.",
        unreadable.join(" and "),
        grants.join(" and "),
        if grants.len() == 1 { "it" } else { "them" }
    )
}

#[cfg(test)]
mod local_observability_tests {
    use super::inject_local_metrics_plugin;
    use crate::model::app_raw::PluginInstallation;
    use crate::model::component::AgentTypeManifestProvisionConfig;
    use crate::model::local_observability::{
        LocalObservabilityCapability, LocalObservabilityStatus,
    };
    use golem_common::model::agent::AgentTypeName;
    use std::collections::{BTreeMap, HashMap};
    use test_r::test;
    use uuid::Uuid;

    fn capability() -> LocalObservabilityCapability {
        LocalObservabilityCapability {
            status: LocalObservabilityStatus::Ready,
            message: None,
            exporter_name: "golem-otlp-exporter".to_string(),
            exporter_version: "1.5.7".to_string(),
            sample_interval_seconds: 5,
            retention_days: 7,
            retention_bytes: 1024,
            discarded_points: 0,
            last_service_sample_unix_nanos: None,
            last_agent_ingest_unix_nanos: None,
        }
    }

    #[test]
    fn injects_metrics_exporter_without_changing_manifest() {
        let agent_type = AgentTypeName("Counter".to_string());
        let mut configs = BTreeMap::from([(
            agent_type.clone(),
            AgentTypeManifestProvisionConfig::default(),
        )]);
        let environment_id = Uuid::parse_str("b33bf3dc-95a3-4fc6-adff-86be32969a8f").unwrap();

        inject_local_metrics_plugin(
            &mut configs,
            &capability(),
            "http://127.0.0.1:19881",
            environment_id,
        );

        let plugin = &configs[&agent_type].plugins[0];
        assert_eq!(plugin.name, "golem-otlp-exporter");
        assert_eq!(plugin.version, "1.5.7");
        assert_eq!(plugin.parameters["signals"], "metrics");
        assert_eq!(plugin.parameters["endpoint"], "http://127.0.0.1:19881");
        assert!(
            plugin.parameters["headers"]
                .contains("x-golem-environment-id=b33bf3dc-95a3-4fc6-adff-86be32969a8f")
        );
    }

    #[test]
    fn manifest_exporter_configuration_wins_over_local_overlay() {
        let agent_type = AgentTypeName("Counter".to_string());
        let custom = PluginInstallation {
            account: Some("owner@example.com".to_string()),
            installation_name: "custom-exporter".to_string(),
            name: "golem-otlp-exporter".to_string(),
            version: "custom".to_string(),
            parameters: HashMap::from([(
                "endpoint".to_string(),
                "https://example.test".to_string(),
            )]),
        };
        let mut configs = BTreeMap::from([(
            agent_type.clone(),
            AgentTypeManifestProvisionConfig {
                plugins: vec![custom],
                ..Default::default()
            },
        )]);

        inject_local_metrics_plugin(
            &mut configs,
            &capability(),
            "http://127.0.0.1:19881",
            Uuid::nil(),
        );

        assert_eq!(configs[&agent_type].plugins.len(), 1);
        assert_eq!(configs[&agent_type].plugins[0].version, "custom");
    }
}

#[cfg(test)]
mod component_config_tests {
    use super::{
        materialize_config_entries, project_local_config_entries, validate_component_config,
    };
    use golem_common::model::agent::AgentConfigSource;
    use golem_common::schema::SchemaType;
    use golem_common::schema::agent::AgentConfigDeclarationSchema;
    use serde_json::json;
    use test_r::test;

    fn declaration(source: AgentConfigSource, path: &[&str]) -> AgentConfigDeclarationSchema {
        AgentConfigDeclarationSchema {
            source,
            path: path.iter().map(|segment| segment.to_string()).collect(),
            value_type: SchemaType::string(),
        }
    }

    #[test]
    fn zero_agent_component_rejects_undeclared_config() {
        let error =
            materialize_config_entries(&[], &[], Some(&json!({ "unknown": "value" }))).unwrap_err();
        assert!(error.to_string().contains("no local declaration"));
        assert!(error.to_string().contains("unknown"));
    }

    #[test]
    fn component_config_requires_object_root() {
        for root in [json!("invalid"), json!(["invalid"]), json!(null)] {
            assert!(materialize_config_entries(&[], &[], Some(&root)).is_err());
        }
        assert!(
            materialize_config_entries(&[], &[], None)
                .unwrap()
                .is_empty()
        );
        assert!(
            materialize_config_entries(&[], &[], Some(&json!({})))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn zero_agent_component_rejects_locally_supplied_secret() {
        let declarations = vec![declaration(AgentConfigSource::Secret, &["token"])];
        let error = materialize_config_entries(
            &declarations,
            &[],
            Some(&json!({ "token": "not-a-secret-reference" })),
        )
        .unwrap_err();
        assert!(error.to_string().contains("secret declarations"));
        assert!(error.to_string().contains("token"));
    }

    #[test]
    fn agent_only_default_is_valid_but_not_projected_to_component_config() {
        let agent_path = vec!["agent".to_string(), "prompt".to_string()];
        let root = json!({ "agent": { "prompt": "helpful" } });
        validate_component_config(&root, &[], &[&agent_path]).unwrap();
        assert!(project_local_config_entries(&[], &root).is_empty());
    }
}

#[cfg(test)]
mod tool_binding_tests {
    use super::{
        effective_remote_tool_bindings, environment_binding_through_owner,
        native_tool_agent_bindings, resolve_config_scope, resolve_dynamic_tool_binding_input,
        resolve_secret_scope, resolve_tool_binding_input, validate_effective_tool_binding,
        validate_tool_binding_references,
    };
    use crate::model::app_raw::{
        ManifestConfigKeyScope, ManifestSecretKeyScope, ToolMiddlewareInstallation,
    };
    use crate::model::cascade::property::tool_bindings::ToolBindingState;
    use crate::model::tool_deployment::{
        ToolEntityPath, ToolValidationCode, ToolValidationSeverity,
    };
    use golem_common::model::account::AccountEmail;
    use golem_common::model::agent::AgentTypeName;
    use golem_common::model::agent_config::CanonicalAgentConfigPath;
    use golem_common::model::agent_secret::CanonicalAgentSecretPath;
    use golem_common::model::component::ComponentName;
    use golem_common::model::json::NormalizedJsonValue;
    use golem_common::model::tool::{
        SecretKeyScope, ToolBindingInput, ToolFilesystemAccess, ToolName,
    };
    use golem_common::model::tool_middleware::ToolMiddlewareMergeMode;
    use golem_common::schema::SchemaGraph;
    use golem_common::schema::tool::{CommandTree, Tool};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;
    use test_r::test;

    #[test]
    fn component_tool_references_are_validated_without_agent_bindings() {
        let names = [
            "missing".to_string(),
            "invalid name".to_string(),
            "middleware".to_string(),
        ];
        let mut issues = Vec::new();
        validate_tool_binding_references(
            &mut issues,
            names.iter(),
            "components.tools",
            None,
            Some(Path::new("golem.yaml")),
            &BTreeMap::new(),
            &BTreeSet::new(),
            false,
        );
        assert_eq!(issues.len(), 3);
        assert_eq!(issues[0].code, ToolValidationCode::UnknownToolReference);
        assert_eq!(issues[1].code, ToolValidationCode::InvalidName);
        assert_eq!(issues[2].code, ToolValidationCode::ReservedMiddleware);
    }

    #[test]
    fn dynamic_import_binding_preserves_explicit_empty_middleware_and_ignores_native_identity() {
        let state = ToolBindingState {
            version: Some("not-used-for-imports".to_string()),
            parameters: [("not-used".to_string(), serde_json::json!(true))]
                .into_iter()
                .collect(),
            account: Some("not-used@example.com".to_string()),
            middleware: Some(Vec::new()),
            middleware_merge_mode: Some(ToolMiddlewareMergeMode::Replace),
            ..Default::default()
        };
        let tool_name = ToolName::try_from("projected-tool").unwrap();
        let agent_name = AgentTypeName("CoderAgent".to_string());
        let mut issues = Vec::new();

        let environment = resolve_dynamic_tool_binding_input(
            &mut issues,
            &tool_name,
            &state,
            "environments.tools",
            None,
            Some(Path::new("golem.yaml")),
        );
        let agent = resolve_dynamic_tool_binding_input(
            &mut issues,
            &tool_name,
            &state,
            "agents.tools",
            Some(&agent_name),
            Some(Path::new("agents.yaml")),
        );

        assert!(issues.is_empty());
        assert_eq!(environment.version, None);
        assert_eq!(environment.account, None);
        assert_eq!(environment.parameters.0, serde_json::json!({}));
        assert_eq!(environment.middleware, Some(Vec::new()));
        assert_eq!(environment.middleware_merge_mode, None);
        assert_eq!(agent.middleware, Some(Vec::new()));
        assert_eq!(
            agent.middleware_merge_mode,
            Some(ToolMiddlewareMergeMode::Replace)
        );
    }

    #[test]
    fn a_binding_of_a_native_tool_is_not_an_unknown_reference() {
        let native = BTreeSet::from([ToolName::try_from("bash").unwrap()]);
        let names = ["bash".to_string()];
        let agent_name = AgentTypeName("ReviewAgent".to_string());

        for (field_prefix, agent_name) in [
            ("environments.tools", None),
            ("agents.tools", Some(&agent_name)),
            ("components.tools", None),
        ] {
            let mut issues = Vec::new();
            validate_tool_binding_references(
                &mut issues,
                names.iter(),
                field_prefix,
                agent_name,
                Some(Path::new("golem.yaml")),
                &BTreeMap::new(),
                &native,
                false,
            );
            assert!(issues.is_empty(), "{field_prefix}");

            // A name that the deployment does not know at all stays an error.
            let mut issues = Vec::new();
            validate_tool_binding_references(
                &mut issues,
                names.iter(),
                field_prefix,
                agent_name,
                Some(Path::new("golem.yaml")),
                &BTreeMap::new(),
                &BTreeSet::new(),
                false,
            );
            assert_eq!(issues.len(), 1, "{field_prefix}");
            assert_eq!(issues[0].code, ToolValidationCode::UnknownToolReference);
        }
    }

    #[test]
    fn projected_tool_reference_is_warning_only_when_imports_exist() {
        for (allow_dynamic, expected_severity) in [
            (true, ToolValidationSeverity::Warning),
            (false, ToolValidationSeverity::Error),
        ] {
            let names = ["projected-tool".to_string()];
            let mut issues = Vec::new();
            validate_tool_binding_references(
                &mut issues,
                names.iter(),
                "environments.tools",
                None,
                Some(Path::new("golem.yaml")),
                &BTreeMap::new(),
                &BTreeSet::new(),
                allow_dynamic,
            );
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].severity, expected_severity);
        }

        let names = ["malformed name".to_string()];
        let mut issues = Vec::new();
        validate_tool_binding_references(
            &mut issues,
            names.iter(),
            "environments.tools",
            None,
            Some(Path::new("golem.yaml")),
            &BTreeMap::new(),
            &BTreeSet::new(),
            true,
        );
        assert_eq!(issues[0].severity, ToolValidationSeverity::Error);
        assert_eq!(issues[0].code, ToolValidationCode::InvalidName);
    }

    fn keys(values: &[&str]) -> SecretKeyScope {
        SecretKeyScope::Keys(
            values
                .iter()
                .map(|value| CanonicalAgentSecretPath(vec![(*value).to_string()]))
                .collect(),
        )
    }

    fn binding(readable: SecretKeyScope, revealable: SecretKeyScope) -> ToolBindingInput {
        ToolBindingInput {
            version: Some("1.0.0".to_string()),
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            account: Some(AccountEmail::new("owner@example.com")),
            config_keys_readable: golem_common::model::tool::ConfigKeyScope::All,
            secret_keys_readable: readable,
            secret_keys_revealable: revealable,
            filesystem_access: Default::default(),
            middleware: None,
            middleware_merge_mode: None,
        }
    }

    fn config_keys(values: &[&str]) -> golem_common::model::tool::ConfigKeyScope {
        golem_common::model::tool::ConfigKeyScope::Keys(
            values
                .iter()
                .map(|value| CanonicalAgentConfigPath(vec![(*value).to_string()]))
                .collect(),
        )
    }

    fn middleware(name: &str) -> golem_common::model::tool_middleware::ToolMiddlewareInstallation {
        golem_common::model::tool_middleware::ToolMiddlewareInstallation {
            name: name.parse().unwrap(),
            version: None,
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            account: None,
            secret_keys_readable: None,
            secret_keys_revealable: None,
            filesystem_access: Default::default(),
        }
    }

    fn native_bash() -> golem_common::model::deployment::DeploymentPlanAmbientToolEntry {
        golem_common::model::deployment::DeploymentPlanAmbientToolEntry {
            release_id: golem_common::model::tool_release::ToolReleaseId::new(),
            name: ToolName::try_from("bash").unwrap(),
            version: golem_common::model::deployment::ToolVersion("1.0.0".into()),
            source_digest: golem_common::model::diff::Hash::default(),
            owner_account_id: golem_common::model::account::AccountId::new(),
            owner_account_email: AccountEmail::new("native@example.com"),
            metadata_version: golem_common::model::deployment::ToolMetadataVersion("1.0.0".into()),
            metadata_digest: golem_common::model::diff::Hash::default(),
            definition: Tool {
                version: "1.0.0".to_string(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree { nodes: Vec::new() },
                schema: SchemaGraph::empty(),
            },
            provision: Default::default(),
            environment_binding: ToolBindingInput {
                filesystem_access: ToolFilesystemAccess::Allowed,
                ..Default::default()
            },
        }
    }

    fn agent_with(
        name: &str,
        binding: Option<ToolBindingState>,
    ) -> (
        AgentTypeName,
        Option<(ToolBindingState, std::path::PathBuf)>,
    ) {
        (
            AgentTypeName(name.to_string()),
            binding.map(|state| (state, std::path::PathBuf::from("golem.yaml"))),
        )
    }

    #[test]
    fn a_native_tool_keeps_the_file_denial_of_the_manifest_for_every_agent_type() {
        let denied = ToolBindingInput {
            filesystem_access: ToolFilesystemAccess::Denied,
            ..Default::default()
        };
        let mut issues = Vec::new();

        let bindings = native_tool_agent_bindings(
            &mut issues,
            &native_bash(),
            Some((&denied, "environments.local.tools.bash")),
            [
                agent_with("Plain", None),
                agent_with(
                    "Wide",
                    Some(ToolBindingState {
                        filesystem_access: ToolFilesystemAccess::Allowed,
                        ..Default::default()
                    }),
                ),
            ],
        );

        // The server gives a native tool its own environment binding, which allows the files.
        // So each agent type must carry the denial, also one with no binding of its own.
        assert_eq!(bindings.len(), 2);
        for binding in bindings.values() {
            assert_eq!(binding.filesystem_access, ToolFilesystemAccess::Denied);
        }
        // The agent type that asks for the files is told that it does not get them.
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].severity, ToolValidationSeverity::Warning);
        assert_eq!(issues[0].code, ToolValidationCode::ScopeOutsideEnvironment);
    }

    #[test]
    fn a_native_tool_without_an_environment_binding_in_the_manifest_gets_only_agent_bindings() {
        let mut issues = Vec::new();

        let bindings = native_tool_agent_bindings(
            &mut issues,
            &native_bash(),
            None,
            [
                agent_with("Plain", None),
                agent_with(
                    "Narrow",
                    Some(ToolBindingState {
                        filesystem_access: ToolFilesystemAccess::Denied,
                        ..Default::default()
                    }),
                ),
            ],
        );

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            bindings.keys().collect::<Vec<_>>(),
            [&AgentTypeName("Narrow".to_string())]
        );
        assert_eq!(
            bindings.values().next().unwrap().filesystem_access,
            ToolFilesystemAccess::Denied
        );
    }

    #[test]
    fn an_agent_type_without_a_binding_gets_the_environment_binding_of_the_manifest() {
        let environment = ToolBindingInput {
            filesystem_access: ToolFilesystemAccess::Denied,
            secret_keys_readable: keys(&["github"]),
            secret_keys_revealable: keys(&["github"]),
            middleware: Some(vec![middleware("audit")]),
            ..Default::default()
        };

        assert_eq!(
            environment_binding_through_owner(&environment, None),
            environment
        );
    }

    #[test]
    fn a_denied_file_access_of_the_environment_holds_under_an_agent_type() {
        let environment = ToolBindingInput {
            filesystem_access: ToolFilesystemAccess::Denied,
            ..Default::default()
        };
        let agent = ToolBindingInput {
            filesystem_access: ToolFilesystemAccess::Allowed,
            ..Default::default()
        };

        let binding = environment_binding_through_owner(&environment, Some(agent));

        assert_eq!(binding.filesystem_access, ToolFilesystemAccess::Denied);
    }

    #[test]
    fn an_agent_type_gets_the_keys_that_its_binding_and_the_environment_binding_allow() {
        let environment = ToolBindingInput {
            config_keys_readable: config_keys(&["region", "tier"]),
            secret_keys_readable: keys(&["github", "gitlab"]),
            secret_keys_revealable: keys(&["github", "gitlab"]),
            ..Default::default()
        };
        let agent = ToolBindingInput {
            version: Some("1.0.0".to_string()),
            config_keys_readable: config_keys(&["tier", "zone"]),
            secret_keys_readable: keys(&["gitlab", "npm"]),
            secret_keys_revealable: keys(&["gitlab", "npm"]),
            filesystem_access: ToolFilesystemAccess::Allowed,
            ..Default::default()
        };

        let binding = environment_binding_through_owner(&environment, Some(agent));

        assert_eq!(binding.config_keys_readable, config_keys(&["tier"]));
        assert_eq!(binding.secret_keys_readable, keys(&["gitlab"]));
        assert_eq!(binding.secret_keys_revealable, keys(&["gitlab"]));
        assert_eq!(binding.filesystem_access, ToolFilesystemAccess::Allowed);
        assert_eq!(binding.version.as_deref(), Some("1.0.0"));
    }

    #[test]
    fn the_middleware_of_the_environment_binding_stays_under_an_agent_type() {
        let environment = ToolBindingInput {
            middleware: Some(vec![middleware("audit")]),
            ..Default::default()
        };
        let names = |binding: &ToolBindingInput| {
            binding.middleware.as_ref().map(|installations| {
                installations
                    .iter()
                    .map(|installation| installation.name.to_string())
                    .collect::<Vec<_>>()
            })
        };

        // An agent type that lists no middleware keeps the list of the environment.
        let plain =
            environment_binding_through_owner(&environment, Some(ToolBindingInput::default()));
        assert_eq!(names(&plain), Some(vec!["audit".to_string()]));

        // Its own list goes before the list of the environment, which is the default mode.
        let before = environment_binding_through_owner(
            &environment,
            Some(ToolBindingInput {
                middleware: Some(vec![middleware("approve")]),
                ..Default::default()
            }),
        );
        assert_eq!(
            names(&before),
            Some(vec!["approve".to_string(), "audit".to_string()])
        );
        assert_eq!(before.middleware_merge_mode, None);

        // The replace mode of the agent type takes the list of the environment away.
        let replaced = environment_binding_through_owner(
            &environment,
            Some(ToolBindingInput {
                middleware: Some(vec![middleware("approve")]),
                middleware_merge_mode: Some(ToolMiddlewareMergeMode::Replace),
                ..Default::default()
            }),
        );
        assert_eq!(names(&replaced), Some(vec!["approve".to_string()]));
        assert_eq!(
            replaced.middleware_merge_mode,
            Some(ToolMiddlewareMergeMode::Replace)
        );

        // No middleware in the two bindings gives no list.
        let none = environment_binding_through_owner(
            &ToolBindingInput::default(),
            Some(ToolBindingInput::default()),
        );
        assert_eq!(none.middleware, None);
    }

    #[test]
    fn secret_scope_layers_are_canonicalized_deduplicated_and_intersected() {
        let mut issues = Vec::new();
        let scope = resolve_secret_scope(
            &mut issues,
            &[
                ManifestSecretKeyScope::All("*".to_string()),
                ManifestSecretKeyScope::Keys(vec![
                    "Credentials.GitHub".to_string(),
                    "credentials.github".to_string(),
                    "credentials.gitlab".to_string(),
                ]),
                ManifestSecretKeyScope::Keys(vec!["credentials.github".to_string()]),
            ],
            ToolEntityPath::tool("grep", "tools.grep.secretKeysReadable"),
            Some(Path::new("golem.yaml")),
        );

        assert!(issues.is_empty());
        assert_eq!(
            scope,
            SecretKeyScope::Keys(BTreeSet::from([CanonicalAgentSecretPath(vec![
                "credentials".to_string(),
                "github".to_string(),
            ])]))
        );
    }

    #[test]
    fn wildcard_inside_secret_scope_list_is_rejected() {
        let mut issues = Vec::new();
        let scope = resolve_secret_scope(
            &mut issues,
            &[ManifestSecretKeyScope::Keys(vec!["*".to_string()])],
            ToolEntityPath::tool("grep", "tools.grep.secretKeysReadable"),
            Some(Path::new("golem.yaml")),
        );

        assert_eq!(scope, SecretKeyScope::Keys(BTreeSet::new()));
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, ToolValidationCode::InvalidSecretScope);
        assert_eq!(issues[0].source.as_deref(), Some(Path::new("golem.yaml")));
    }

    #[test]
    fn config_scope_uses_config_path_type_and_canonicalization() {
        let mut issues = Vec::new();
        let scope = resolve_config_scope(
            &mut issues,
            &[ManifestConfigKeyScope::Keys(vec![
                "Service.APIKey".to_string(),
                "service.api-key".to_string(),
            ])],
            ToolEntityPath::tool("grep", "tools.grep.configKeysReadable"),
            Some(Path::new("golem.yaml")),
        );

        assert!(issues.is_empty());
        assert_eq!(
            scope,
            golem_common::model::tool::ConfigKeyScope::Keys(BTreeSet::from([
                CanonicalAgentConfigPath(vec!["service".to_string(), "apiKey".to_string()]),
            ]))
        );
    }

    #[test]
    fn config_scope_layers_only_narrow_inherited_authority() {
        use golem_common::model::tool::ConfigKeyScope;

        let keys = |paths: &[&str]| {
            ManifestConfigKeyScope::Keys(paths.iter().map(|path| path.to_string()).collect())
        };
        let resolve = |layers: Vec<ManifestConfigKeyScope>| {
            let mut issues = Vec::new();
            let scope = resolve_config_scope(
                &mut issues,
                &layers,
                ToolEntityPath::tool("probe", "tools.probe.configKeysReadable"),
                Some(Path::new("golem.yaml")),
            );
            assert!(issues.is_empty());
            scope
        };
        let expected = |paths: &[&str]| {
            ConfigKeyScope::Keys(
                paths
                    .iter()
                    .map(|path| CanonicalAgentConfigPath(vec![path.to_string()]))
                    .collect(),
            )
        };

        assert_eq!(resolve(vec![]), ConfigKeyScope::All);
        assert_eq!(
            resolve(vec![keys(&["allowed", "shared"])]),
            expected(&["allowed", "shared"])
        );
        assert_eq!(resolve(vec![keys(&[])]), expected(&[]));
        assert_eq!(
            resolve(vec![
                keys(&["allowed"]),
                ManifestConfigKeyScope::All("*".to_string())
            ]),
            expected(&["allowed"]),
            "a later wildcard must not broaden a concrete inherited scope"
        );
        assert_eq!(
            resolve(vec![
                keys(&["allowed", "shared"]),
                keys(&["shared", "extra"])
            ]),
            expected(&["shared"])
        );
    }

    #[test]
    fn environment_and_agent_secret_policies_are_checked_as_one_effective_binding() {
        let environment = binding(SecretKeyScope::All, keys(&["github"]));
        let agent = binding(keys(&["gitlab"]), SecretKeyScope::All);
        let mut issues = Vec::new();

        validate_effective_tool_binding(
            &mut issues,
            &ToolName::try_from("grep").unwrap(),
            Some(&environment),
            Some("environments.local.tools.grep"),
            &agent,
            true,
            &AgentTypeName("CoderAgent".to_string()),
            Path::new("agents.yaml"),
        );

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, ToolValidationCode::RevealableScopeNarrowed);
        assert_eq!(issues[0].severity, ToolValidationSeverity::Warning);
        assert_eq!(issues[0].source.as_deref(), Some(Path::new("agents.yaml")));
    }

    #[test]
    fn keys_of_an_agent_binding_that_the_environment_does_not_allow_are_reported() {
        let check = |environment: &ToolBindingInput,
                     environment_binding_path: Option<&str>,
                     agent: &ToolBindingInput,
                     agent_lists_revealable_secrets: bool| {
            let mut issues = Vec::new();
            validate_effective_tool_binding(
                &mut issues,
                &ToolName::try_from("bash").unwrap(),
                Some(environment),
                environment_binding_path,
                agent,
                agent_lists_revealable_secrets,
                &AgentTypeName("ReviewAgent".to_string()),
                Path::new("golem.yaml"),
            );
            issues
        };
        let fields = |issues: &[super::ToolValidationIssue]| {
            issues
                .iter()
                .map(|issue| issue.path.field_path.clone())
                .collect::<Vec<_>>()
        };
        let path = Some("environments.production.tools.bash");
        let no_limit = binding(SecretKeyScope::All, SecretKeyScope::All);
        let github = binding(keys(&["github"]), keys(&["github"]));
        let no_secrets = binding(keys(&[]), keys(&[]));

        // The agent type lists a secret that the environment does not list.
        let issues = check(
            &github,
            path,
            &binding(keys(&["github", "gitlab"]), keys(&["github"])),
            true,
        );
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, ToolValidationCode::ScopeOutsideEnvironment);
        assert_eq!(issues[0].severity, ToolValidationSeverity::Warning);
        assert_eq!(issues[0].path.field_path, "tools.bash.secretKeysReadable");
        assert!(
            issues[0].message.contains("gitlab"),
            "{}",
            issues[0].message
        );
        assert!(
            !issues[0].message.contains("github"),
            "{}",
            issues[0].message
        );
        assert!(
            issues[0]
                .message
                .contains("environments.production.tools.bash.secretKeysReadable"),
            "{}",
            issues[0].message
        );

        // A revealable scope that the agent type wrote is reported in the same way.
        assert_eq!(
            fields(&check(&no_secrets, path, &github, true)),
            [
                "tools.bash.secretKeysReadable",
                "tools.bash.secretKeysRevealable"
            ]
        );

        // Without one, the revealable scope is a copy of the readable scope: one report.
        assert_eq!(
            fields(&check(&no_secrets, path, &github, false)),
            ["tools.bash.secretKeysReadable"]
        );

        // The same for a config key.
        let mut environment = no_limit.clone();
        environment.config_keys_readable =
            golem_common::model::tool::ConfigKeyScope::Keys(BTreeSet::from([
                CanonicalAgentConfigPath(vec!["region".to_string()]),
            ]));
        let mut agent = no_limit.clone();
        agent.config_keys_readable =
            golem_common::model::tool::ConfigKeyScope::Keys(BTreeSet::from([
                CanonicalAgentConfigPath(vec!["level".to_string()]),
            ]));
        let issues = check(&environment, path, &agent, true);
        assert_eq!(fields(&issues), ["tools.bash.configKeysReadable"]);
        assert!(issues[0].message.contains("level"), "{}", issues[0].message);

        // An agent binding with no scope takes the scope of the environment.
        assert!(check(&github, path, &no_limit, true).is_empty());

        // An environment with no scope allows every key.
        let gitlab = binding(keys(&["gitlab"]), keys(&["gitlab"]));
        assert!(check(&no_limit, path, &gitlab, true).is_empty());

        // A binding that the manifest does not own gives no advice about the manifest.
        assert!(check(&no_secrets, None, &github, true).is_empty());
    }

    #[test]
    fn file_access_of_an_agent_binding_that_the_environment_denies_is_reported() {
        use ToolFilesystemAccess::{Allowed, Denied, Unset};
        let with_access = |access| {
            let mut binding = binding(SecretKeyScope::All, SecretKeyScope::All);
            binding.filesystem_access = access;
            binding
        };
        let check = |environment: ToolFilesystemAccess,
                     environment_binding_path: Option<&str>,
                     agent: ToolFilesystemAccess| {
            let mut issues = Vec::new();
            validate_effective_tool_binding(
                &mut issues,
                &ToolName::try_from("bash").unwrap(),
                Some(&with_access(environment)),
                environment_binding_path,
                &with_access(agent),
                true,
                &AgentTypeName("ReviewAgent".to_string()),
                Path::new("golem.yaml"),
            );
            issues
        };
        let path = Some("environments.production.tools.bash");

        let issues = check(Denied, path, Allowed);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, ToolValidationCode::ScopeOutsideEnvironment);
        assert_eq!(issues[0].severity, ToolValidationSeverity::Warning);
        assert_eq!(issues[0].path.field_path, "tools.bash.filesystemAccess");
        assert!(
            issues[0]
                .message
                .contains("environments.production.tools.bash.filesystemAccess"),
            "{}",
            issues[0].message
        );

        // Only an agent type that asks for the files, on an environment that denies them.
        for (environment, agent) in [
            (Denied, Denied),
            (Denied, Unset),
            (Allowed, Allowed),
            (Allowed, Denied),
            (Unset, Allowed),
        ] {
            assert!(
                check(environment, path, agent).is_empty(),
                "{environment:?} {agent:?}"
            );
        }

        // A binding that the manifest does not own gives no advice about the manifest.
        assert!(check(Denied, None, Allowed).is_empty());
    }

    #[test]
    fn remote_diff_binding_matches_server_parameter_merge_and_scope_intersection() {
        let agent_name = AgentTypeName("CoderAgent".to_string());
        let mut environment = binding(SecretKeyScope::All, keys(&["github", "gitlab"]));
        environment.parameters =
            NormalizedJsonValue::new(serde_json::json!({"shared": "environment", "base": 1}));
        let mut agent = binding(keys(&["github"]), SecretKeyScope::All);
        agent.parameters =
            NormalizedJsonValue::new(serde_json::json!({"shared": "agent", "extra": 2}));

        let bindings = effective_remote_tool_bindings(
            &BTreeMap::from([(agent_name.clone(), ComponentName("component".to_string()))]),
            Some(&environment),
            &BTreeMap::from([(agent_name.clone(), agent)]),
        );
        let effective = bindings.get(&agent_name).unwrap();

        assert_eq!(
            effective.parameters.0,
            serde_json::json!({"base": 1, "extra": 2, "shared": "agent"})
        );
        assert_eq!(effective.secret_keys_readable, keys(&["github"]));
        assert_eq!(effective.secret_keys_revealable, keys(&["github"]));
    }

    #[test]
    fn agent_binding_materialization_preserves_middleware_chain_and_merge_mode() {
        let tool_name = ToolName::try_from("grep").unwrap();
        let definition = Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: Vec::new() },
            schema: SchemaGraph::empty(),
        };
        let state = ToolBindingState {
            filesystem_access: ToolFilesystemAccess::Allowed,
            middleware: Some(vec![ToolMiddlewareInstallation::Shortcut(
                "audit@2.0.0".to_string(),
            )]),
            middleware_merge_mode: Some(ToolMiddlewareMergeMode::Replace),
            ..Default::default()
        };
        let mut issues = Vec::new();

        let binding = resolve_tool_binding_input(
            &mut issues,
            &tool_name,
            &definition,
            &AccountEmail::new("owner@example.com"),
            &state,
            "environments.tools",
            Some(&AgentTypeName("Agent".to_string())),
            Some(Path::new("agents.yaml")),
        )
        .unwrap();

        assert!(issues.is_empty());
        assert_eq!(binding.filesystem_access, ToolFilesystemAccess::Allowed);
        assert_eq!(
            binding.middleware_merge_mode,
            Some(ToolMiddlewareMergeMode::Replace)
        );
        let middleware = binding.middleware.unwrap();
        assert_eq!(middleware.len(), 1);
        assert_eq!(middleware[0].name.as_str(), "audit");
        assert_eq!(middleware[0].version.as_deref(), Some("2.0.0"));
    }

    #[test]
    fn environment_parameters_only_binding_has_no_middleware_merge_mode() {
        let tool_name = ToolName::try_from("grep").unwrap();
        let definition = Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: Vec::new() },
            schema: SchemaGraph::empty(),
        };
        let mut state = ToolBindingState::default();
        state
            .parameters
            .insert("limit".to_string(), serde_json::json!(5));
        let mut issues = Vec::new();

        let binding = resolve_tool_binding_input(
            &mut issues,
            &tool_name,
            &definition,
            &AccountEmail::new("owner@example.com"),
            &state,
            "environments.tools",
            None,
            Some(Path::new("golem.yaml")),
        )
        .unwrap();

        assert!(issues.is_empty());
        assert_eq!(binding.parameters.0, serde_json::json!({ "limit": 5 }));
        assert_eq!(binding.middleware, None);
        assert_eq!(binding.middleware_merge_mode, None);
    }

    #[test]
    fn agent_binding_distinguishes_omitted_and_explicit_merge_mode() {
        let tool_name = ToolName::try_from("grep").unwrap();
        let definition = Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree { nodes: Vec::new() },
            schema: SchemaGraph::empty(),
        };
        let owner = AccountEmail::new("owner@example.com");
        let agent_name = AgentTypeName("Agent".to_string());
        let materialize = |state: &ToolBindingState| {
            resolve_tool_binding_input(
                &mut Vec::new(),
                &tool_name,
                &definition,
                &owner,
                state,
                "agents.tools",
                Some(&agent_name),
                Some(Path::new("agents.yaml")),
            )
            .unwrap()
        };

        assert_eq!(
            materialize(&ToolBindingState::default()).middleware_merge_mode,
            None
        );
        assert_eq!(
            materialize(&ToolBindingState {
                middleware_merge_mode: Some(ToolMiddlewareMergeMode::Append),
                ..Default::default()
            })
            .middleware_merge_mode,
            Some(ToolMiddlewareMergeMode::Append)
        );
    }
}

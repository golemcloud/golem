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

use crate::app::build::check::{
    create_claude_symlink_if_needed, plan_dependency_fixes, resolve_claude_skills_context,
};
use crate::app::context::{BuildContext, ResolvedEnvironmentTools, ResolvedMcpDiagnostic};
use crate::app::error::CustomCommandError;
use crate::app::template::AppTemplateName;
use crate::app::template::TemplateDescription;
use crate::app::template::TemplateListView;
use crate::command::builtin_exec_subcommands;
use crate::command::exec::ExecSubcommand;
use crate::command::shared_args::{
    BuildArgs, ForceBuildArg, OptionalComponentNames, PostDeployArgs,
};
use crate::command_handler::Handlers;
use crate::command_handler::app::deploy_diff::{
    DeployDetails, DeployDiff, DeployDiffKind, DeployQuickDiff, DeployableManifest,
    RollbackDetails, RollbackDiff, RollbackEntityDetails, RollbackQuickDiff,
};
use crate::command_handler::app::template::TemplateHandler;
use crate::command_handler::app::tool_middleware::{
    GrantExecutionDecision, ReconciliationPlan as ToolMiddlewareGrantPlan,
    ResolvedToolMiddlewareGrants, grant_execution_decision,
};
use crate::command_handler::app::version_strategy::{ResolvedAppVersionSource, compute_version};
use crate::command_handler::component::staging::ComponentStager;
use crate::command_handler::template::EnvVarRenderer;
use crate::context::Context;
use crate::error::service::{MapServiceError, ServiceError};
use crate::error::{HintError, NonSuccessfulExit};
use crate::fs;
use crate::fuzzy::{Error, FuzzySearch, Match};
use crate::log::{
    LogColorize, LogIndent, LogOutput, Output, log_action, log_error, log_failed_to,
    log_finished_ok, log_finished_up_to_date, log_preformatted, log_skipping_up_to_date, log_warn,
    log_warn_action, logged_failed_to, logged_finished_or_failed_to, logln,
};
use crate::model::agent::AgentTypeListView;
use crate::model::agent::AgentTypeView;
use crate::model::agent::AgentUpdateMode;
use crate::model::app::{
    AppBuildStep, ApplicationComponentSelectMode, BuildConfig, BuildResult, BuildSizeReport,
    CleanMode, DynamicHelpSections, EnvironmentToolBridgeRequests, WithSource,
};
use crate::model::component::{
    PendingRemoteInitialFile, RemoteToolMiddlewareDeploymentPlan,
    ResolvedManifestComponentsAndTools, ToolManifestProvisionConfig, processor_staging_order,
};
use crate::model::config::{collect_unused_leaf_paths, value_at_path};
use crate::model::deploy::{
    DeployConfig, DeployError, DeployResult, DeploySummary, EnvironmentSetupPlan,
    EnvironmentToolGrantPlanAction, EnvironmentToolGrantPlanEntry, EnvironmentToolGrantPlanView,
    PostDeployError, PostDeployResult, PostDeploySummary, ToolPublicationPlan,
    UpdateStagedComponentError, build_environment_setup_plan, preferred_source_language_for_setup,
};
use crate::model::deploy::{
    DeployPlanView, UploadSizes, log_unified_diff, log_unified_diff_for_path,
};
use crate::model::deploy::{DeploymentListView, DeploymentNewView};
use crate::model::environment::{EnvironmentResolveMode, ResolvedEnvironmentIdentity};
use crate::model::help::AvailableComponentNamesHelp;
use crate::model::language::GuestLanguage;
use crate::model::text_format::{log_fuzzy_matches, log_text_view};
use crate::model::tool_release::ResolvedToolGrants;
use anyhow::{Context as _, anyhow, bail};
use colored::Colorize;
use futures_util::{StreamExt, TryStreamExt, stream};
use golem_client::api::{
    AgentSecretsClient, ApplicationClient, ComponentClient, EnvironmentClient,
    EnvironmentToolGrantsClient, EnvironmentToolMiddlewareGrantsClient, ResourcesClient,
    RetryPoliciesClient,
};
use golem_client::model::{ApplicationCreation, DeploymentCreation, DeploymentRollback};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentConfigSource, AgentTypeName, DeployedRegisteredAgentType};
use golem_common::model::agent_secret::{AgentSecretPath, CanonicalAgentSecretPath};
use golem_common::model::application::ApplicationName;
use golem_common::model::component::{ComponentDto, ComponentName};
use golem_common::model::deployment::{
    CurrentDeployment, DeploymentAgentSecretDefault, DeploymentPlanComponentEntry,
    DeploymentPlanHttpApiDeploymentEntry, DeploymentRevision, DeploymentVersion,
};
use golem_common::model::diff;
use golem_common::model::diff::{Diffable, Hashable};
use golem_common::model::domain_registration::Domain;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::environment_tool_grant::{
    EnvironmentToolGrantCreation, EnvironmentToolGrantDeletion, EnvironmentToolGrantId,
    EnvironmentToolGrantReconciliation, EnvironmentToolGrantWithDetails, EnvironmentToolValidation,
};
use golem_common::model::environment_tool_middleware_grant::{
    EnvironmentToolMiddlewareGrantCreation, EnvironmentToolMiddlewareGrantDeletion,
    EnvironmentToolMiddlewareGrantReconciliation, EnvironmentToolMiddlewareValidation,
};
use golem_common::model::mcp_import::{
    McpImportAuthInput, McpImportBasicAuth, McpImportDeployment,
};
use golem_common::model::tool::ToolName;
use golem_common::model::tool_middleware::ToolMiddlewareName;
use golem_common::model::tool_middleware_release::{
    ToolMiddlewarePublication, ToolMiddlewarePublicationPlanEntry, ToolMiddlewareReleaseById,
    ToolMiddlewareReleaseReference,
};
use golem_common::model::tool_release::{ToolPublication, ToolReleaseReference};
use golem_common::schema::agent::{AgentConfigDeclarationSchema, agent_secret_value_schema};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::validation::is_equivalent_cross_graph;
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use strum::IntoEnumIterator;
use tracing::debug;

mod deploy_diff;
mod template;
pub(crate) mod tool_middleware;
mod version_strategy;

pub(crate) fn resolve_mcp_import_env_vars(
    import: McpImportDeployment,
    index: usize,
) -> anyhow::Result<McpImportDeployment> {
    let renderer = crate::command_handler::template::EnvVarRenderer::new();
    let render = |field: &str, value: String| {
        renderer.render_str(&value).map_err(|err| {
            let missing = renderer.missing_env_vars(&value, &err);
            if missing.is_empty() {
                anyhow::anyhow!("Failed to resolve MCP import {index} field {field}")
            } else {
                anyhow::anyhow!(
                    "Failed to resolve MCP import {index} field {field}; missing environment variables: {}",
                    missing.join(", ")
                )
            }
        })
    };
    let render_list = |field: &str, values: Option<Vec<String>>| {
        values
            .map(|values| {
                values
                    .into_iter()
                    .map(|value| render(field, value))
                    .collect()
            })
            .transpose()
    };

    Ok(McpImportDeployment {
        url: render("url", import.url)?,
        auth: import
            .auth
            .map(|auth| {
                Ok::<_, anyhow::Error>(McpImportAuthInput {
                    bearer: auth.bearer.map(|v| render("auth.bearer", v)).transpose()?,
                    basic: auth
                        .basic
                        .map(|basic| {
                            Ok::<_, anyhow::Error>(McpImportBasicAuth {
                                user: render("auth.basic.user", basic.user)?,
                                password: render("auth.basic.password", basic.password)?,
                            })
                        })
                        .transpose()?,
                })
            })
            .transpose()?,
        security_scheme: import
            .security_scheme
            .map(|name| {
                render("securityScheme", name.0)
                    .map(golem_common::model::security_scheme::SecuritySchemeName)
            })
            .transpose()?,
        prefix: import.prefix.map(|v| render("prefix", v)).transpose()?,
        include: render_list("include", import.include)?,
        exclude: render_list("exclude", import.exclude)?,
        version: import.version.map(|v| render("version", v)).transpose()?,
    })
}

fn should_resolve_mcp_imports(
    has_imports: bool,
    requests: &EnvironmentToolBridgeRequests,
    ambient_names: &BTreeSet<String>,
) -> bool {
    has_imports
        && (requests.wildcard
            || requests
                .names
                .iter()
                .any(|name| !ambient_names.contains(name)))
}

fn register_ambient_tool_name(
    name: &ToolName,
    definition_name: Option<&str>,
    application_tool_names: &BTreeSet<String>,
    ambient_names: &mut BTreeSet<String>,
) -> anyhow::Result<()> {
    let definition_name = definition_name
        .ok_or_else(|| anyhow!("Ambient tool '{name}' has a definition without a name"))?;
    if definition_name != name.as_str() {
        bail!("Ambient tool '{name}' has mismatched definition name '{definition_name}'");
    }
    if application_tool_names.contains(definition_name) {
        bail!("Ambient tool '{name}' conflicts with an application tool implementation");
    }
    if !ambient_names.insert(definition_name.to_string()) {
        bail!("Selected environment contains multiple ambient tools named '{name}'");
    }
    Ok(())
}

/// The names that an MCP import must not supply: the names of the default tools for which the
/// deployment has a tool. That tool can be a default tool, a tool of the application, or a
/// native tool of the server, which the server puts into each deployment. The server has the
/// same rule when it makes the deployment.
fn reserved_default_tool_names(
    default_tools: impl IntoIterator<Item = ToolName>,
    application_tool_names: &BTreeSet<String>,
    native_tool_names: &BTreeSet<ToolName>,
) -> BTreeSet<ToolName> {
    default_tools
        .into_iter()
        .chain(
            golem_common::model::tool::DEFAULT_TOOLS
                .iter()
                .filter_map(|tool| ToolName::try_from(tool.name).ok())
                .filter(|name| {
                    application_tool_names.contains(name.as_str())
                        || native_tool_names.contains(name)
                }),
        )
        .collect()
}

/// The MCP-imported tools, as `(import index, tool name)`, that have the name of a default tool.
fn mcp_tools_named_like_default_tools<'a>(
    imported: impl IntoIterator<Item = (u32, &'a str)>,
    default_tools: &BTreeSet<ToolName>,
) -> Vec<(u32, String)> {
    imported
        .into_iter()
        .filter(|(_, name)| default_tools.iter().any(|tool| tool.as_str() == *name))
        .map(|(import_index, name)| (import_index, name.to_string()))
        .collect()
}

fn canonical_mcp_diagnostic_name(prefix: Option<&str>, upstream_name: &str) -> String {
    let sanitized = golem_mcp_import::tool::sanitize_name(upstream_name);
    prefix
        .map(|prefix| format!("{prefix}-{sanitized}"))
        .unwrap_or(sanitized)
}

fn resolved_mcp_diagnostics(
    import_prefixes: &[Option<String>],
    diagnostics: Vec<golem_client::model::McpResolvedDiagnostic>,
    requests: &EnvironmentToolBridgeRequests,
) -> Vec<ResolvedMcpDiagnostic> {
    diagnostics
        .into_iter()
        .filter_map(|diagnostic| {
            let canonical_name = canonical_mcp_diagnostic_name(
                import_prefixes
                    .get(diagnostic.import_index as usize)
                    .and_then(Option::as_deref),
                &diagnostic.upstream_name,
            );
            if golem_mcp_import::tool::is_filter_rejection(&diagnostic.reason)
                && !requests.names.contains(&canonical_name)
            {
                return None;
            }
            Some(ResolvedMcpDiagnostic {
                canonical_name,
                import_index: diagnostic.import_index,
                upstream_name: diagnostic.upstream_name,
                reason: diagnostic.reason,
            })
        })
        .collect()
}

pub struct AppCommandHandler {
    ctx: Arc<Context>,
}

struct ToolGrantReconciliationPlan {
    creations: Vec<ToolReleaseReference>,
    reference_updates: Vec<ToolReleaseReference>,
    /// For each reference update, the grant of the release that the environment has in the
    /// other reference mode.
    reference_update_grants: BTreeMap<ToolReleaseReference, EnvironmentToolGrantWithDetails>,
    deletions: Vec<EnvironmentToolGrantId>,
    view: EnvironmentToolGrantPlanView,
    resolved_grants: ResolvedToolGrants,
}

impl ToolGrantReconciliationPlan {
    fn has_changes(&self) -> bool {
        self.view.has_changes()
    }

    fn requires_access_changes(&self) -> bool {
        !self.creations.is_empty() || !self.reference_updates.is_empty()
    }

    fn retain_access_changes(&mut self) {
        self.deletions.clear();
        self.view.entries.retain(|entry| {
            matches!(
                entry.action,
                EnvironmentToolGrantPlanAction::Create
                    | EnvironmentToolGrantPlanAction::UpdateReference
            )
        });
    }

    fn upserts(&self) -> impl Iterator<Item = &ToolReleaseReference> {
        self.creations.iter().chain(&self.reference_updates)
    }

    /// Lets each of `references` use the grant that the environment has for its release in the
    /// other reference mode. This is for a run that changes no grant: the release is granted,
    /// and a deployment accepts a grant in either mode. The plan still shows the change of
    /// mode that a deployment makes.
    fn reuse_grants_in_other_reference_mode<'a>(
        &mut self,
        references: impl IntoIterator<Item = &'a ToolReleaseReference>,
    ) {
        for reference in references {
            let Some(grant) = self.reference_update_grants.remove(reference) else {
                continue;
            };
            self.reference_updates.retain(|update| update != reference);
            self.deletions
                .retain(|deletion| *deletion != grant.grant.id);
            self.resolved_grants.insert(reference.clone(), grant);
        }
    }
}

fn tool_grant_plan_entry(
    action: EnvironmentToolGrantPlanAction,
    reference: &ToolReleaseReference,
    grant_id: Option<EnvironmentToolGrantId>,
) -> EnvironmentToolGrantPlanEntry {
    match reference {
        ToolReleaseReference::ById(reference) => EnvironmentToolGrantPlanEntry {
            action,
            release_id: Some(reference.release_id),
            account: None,
            name: None,
            version: None,
            grant_id,
        },
        ToolReleaseReference::ByCoordinates(reference) => EnvironmentToolGrantPlanEntry {
            action,
            release_id: None,
            account: Some(reference.account.to_string()),
            name: Some(reference.name.to_string()),
            version: Some(reference.version.clone()),
            grant_id,
        },
    }
}

fn build_tool_grant_reconciliation_plan(
    desired: &[ToolReleaseReference],
    current: &[EnvironmentToolGrantWithDetails],
) -> ToolGrantReconciliationPlan {
    let mut creations = Vec::new();
    let mut reference_updates = Vec::new();
    let mut reference_update_grants = BTreeMap::new();
    let mut reference_update_grant_ids = BTreeSet::new();
    let mut deletions = Vec::new();
    let mut entries = Vec::new();
    let resolved_grants = ResolvedToolGrants::from_current(desired, current);

    for reference in desired {
        if resolved_grants.get(reference).is_none() {
            let (action, grant_id) = if let Some(grant) =
                ResolvedToolGrants::find_automatic_reference_mode_mismatch(current, reference)
            {
                reference_updates.push(reference.clone());
                reference_update_grants.insert(reference.clone(), grant.clone());
                reference_update_grant_ids.insert(grant.grant.id);
                (
                    EnvironmentToolGrantPlanAction::UpdateReference,
                    Some(grant.grant.id),
                )
            } else {
                creations.push(reference.clone());
                (EnvironmentToolGrantPlanAction::Create, None)
            };
            entries.push(tool_grant_plan_entry(action, reference, grant_id));
        }
    }

    for grant in current {
        if resolved_grants.contains_grant(grant.grant.id) {
            continue;
        }
        if reference_update_grant_ids.contains(&grant.grant.id) {
            deletions.push(grant.grant.id);
            continue;
        }
        let action = if grant.grant.protected {
            EnvironmentToolGrantPlanAction::RetainProtected
        } else if grant.grant.automatic {
            deletions.push(grant.grant.id);
            EnvironmentToolGrantPlanAction::Delete
        } else {
            EnvironmentToolGrantPlanAction::RetainAdministratorManaged
        };
        entries.push(EnvironmentToolGrantPlanEntry {
            action,
            release_id: Some(grant.release.id),
            account: Some(grant.release_owner.email.to_string()),
            name: Some(grant.release.name.to_string()),
            version: Some(grant.release.version.clone()),
            grant_id: Some(grant.grant.id),
        });
    }

    ToolGrantReconciliationPlan {
        creations,
        reference_updates,
        reference_update_grants,
        deletions,
        view: EnvironmentToolGrantPlanView { entries },
        resolved_grants,
    }
}

/// The default tools for which the plan makes a grant.
fn default_tools_to_grant(
    plan: &ToolGrantReconciliationPlan,
    default_tools: &[(ToolName, ToolReleaseReference)],
) -> Vec<ToolName> {
    default_tools
        .iter()
        .filter(|(_, reference)| plan.creations.contains(reference))
        .map(|(name, _)| name.clone())
        .collect()
}

impl AppCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn cmd_install(
        &self,
        flags: &crate::command::GolemCliGlobalFlags,
        source: &str,
        trust_store: Option<&Path>,
    ) -> anyhow::Result<()> {
        let installed =
            crate::package::install(flags, source, trust_store, self.ctx.cancellation().token())
                .await?;
        self.ctx.log_handler().log_output(installed)
    }

    pub async fn cmd_pack(&self, output: PathBuf) -> anyhow::Result<()> {
        let report = {
            let _operation = self.ctx.start_application_operation().await?;
            self.ctx.reload_application().await?;
            self.prepare_packages().await?;
            let (report, bytes) = self.ctx.component_handler().pack_application().await?;
            crate::package::write_package(&output, &bytes)?;
            report
        };
        self.ctx.log_handler().log_output(report)
    }

    pub async fn cmd_publish(&self) -> anyhow::Result<()> {
        let (report, _) = {
            let _operation = self.ctx.start_application_operation().await?;
            self.ctx.reload_application().await?;
            self.prepare_packages().await?;
            self.ctx.component_handler().pack_application().await?
        };
        self.ctx.log_handler().log_output(report)
    }

    pub async fn exec_custom_command(&self, subcommand: ExecSubcommand) -> anyhow::Result<()> {
        match subcommand {
            ExecSubcommand::CustomCommand(command) => self.cmd_custom_command(command).await,
        }
    }

    pub async fn cmd_new(
        &self,
        application_path: Option<PathBuf>,
        application_name: Option<ApplicationName>,
        component_name: Option<ComponentName>,
        template_names: Vec<AppTemplateName>,
    ) -> anyhow::Result<()> {
        TemplateHandler::new(self)
            .cmd_new(
                application_path,
                application_name,
                component_name,
                template_names,
            )
            .await
    }

    pub async fn cmd_build(
        &self,
        component_name: OptionalComponentNames,
        build_args: BuildArgs,
    ) -> anyhow::Result<()> {
        let build_config = {
            let mut build_config = BuildConfig::new()
                .with_steps_filter(build_args.step.into_iter().collect())
                .with_skip_up_to_date_checks(build_args.force_build.force_build)
                .with_skip_check(build_args.skip_check)
                .with_size_report(build_args.gzip_size);

            if let Some(repl_bridge_sdk_target) = build_args.repl_bridge_sdk_target {
                let app_ctx = self.ctx.app_context_lock().await;
                let app_ctx = app_ctx.some_or_err()?;
                build_config = build_config.with_repl_bridge_sdk_target(
                    app_ctx.new_repl_bridge_sdk_target(repl_bridge_sdk_target),
                );
            }

            build_config
        };

        let result = self
            .build(
                &build_config,
                component_name.component_name,
                &ApplicationComponentSelectMode::CurrentDir,
            )
            .await;

        logln("");
        match result {
            Ok(summary) => {
                logged_finished_or_failed_to(Ok(()), "building", "build application")?;
                self.ctx.log_handler().log_output(summary)
            }
            Err(error) => logged_finished_or_failed_to(Err(error), "building", "build application"),
        }
    }

    pub async fn cmd_clean(&self, component_name: OptionalComponentNames) -> anyhow::Result<()> {
        let result = self
            .clean(
                component_name.component_name,
                &ApplicationComponentSelectMode::CurrentDir,
            )
            .await;

        logln("");
        let outcome = logged_finished_or_failed_to(result, "cleaning", "clean application");
        if outcome.is_ok() {
            self.ctx
                .log_handler()
                .log_output(crate::model::app::CleanResult { cleaned: true })?;
        }
        outcome
    }

    pub async fn cmd_deploy(
        &self,
        plan: bool,
        stage: bool,
        approve_staging_steps: bool,
        full_diff: bool,
        version: Option<String>,
        revision: Option<DeploymentRevision>,
        force_build: ForceBuildArg,
        post_deploy_args: PostDeployArgs,
        repl_bridge_sdk_target: Option<GuestLanguage>,
    ) -> anyhow::Result<()> {
        let deploy_result = {
            if let Some(version) = version {
                self.deploy_by_version(version, plan, full_diff, post_deploy_args)
                    .await
            } else if let Some(revision) = revision {
                self.deploy_by_revision(revision, plan, full_diff, post_deploy_args)
                    .await
            } else {
                self.deploy(DeployConfig {
                    plan,
                    stage,
                    approve_staging_steps,
                    full_diff,
                    force_build: Some(force_build),
                    post_deploy_args,
                    repl_bridge_sdk_target,
                    skip_build: false,
                })
                .await
            }
        };

        logln("");
        log_action("Summary", "");
        let _indent = LogIndent::new();

        fn logged_post_deploy_result(post_deploy_result: PostDeployResult) -> anyhow::Result<()> {
            match post_deploy_result {
                Ok(ok) => {
                    match ok {
                        PostDeploySummary::NoRequestedChanges => {
                            // NOP
                        }
                        PostDeploySummary::NoDeployment => {
                            log_warn_action(
                                "Skipped",
                                "post deployment steps, the environment has no deployment yet",
                            );
                        }
                        PostDeploySummary::AgentUpdateOk => {
                            log_finished_ok("post deployment steps, updated all agents");
                        }
                        PostDeploySummary::AgentRedeployOk => {
                            log_finished_ok("post deployment steps, redeployed all agents");
                        }
                        PostDeploySummary::AgentDeleteOk => {
                            log_finished_ok("post deployment steps, deleted all agents");
                        }
                    }
                    Ok(())
                }
                Err(err) => match err {
                    PostDeployError::PrepareError(err) => {
                        logged_failed_to(err, "prepare deployment steps")
                    }
                    PostDeployError::AgentUpdateError(err) => {
                        logged_failed_to(err, "update agents")
                    }
                    PostDeployError::AgentRedeployError(err) => {
                        logged_failed_to(err, "redeploy agents")
                    }
                    PostDeployError::AgentDeleteError(err) => {
                        logged_failed_to(err, "delete agents")
                    }
                },
            }
        }

        fn log_deployment_status(label: &str, status: &str) {
            logln(format!(
                "{} {} {}",
                "Deployment:".log_color_help_group(),
                label,
                status,
            ));
        }

        fn log_environment_setup_status(label: &str, status: &str) {
            logln(format!(
                "{} {} {}",
                "Environment setup:".log_color_help_group(),
                label,
                status,
            ));
        }
        let outcome: anyhow::Result<()> = match deploy_result {
            Ok(ok) => match ok {
                DeploySummary::PlanOk => {
                    log_finished_ok("planning");
                    Ok(())
                }
                DeploySummary::PlanUpToDate => {
                    log_finished_up_to_date(
                        "deployment planning, no changes are required for the environment",
                    );
                    Ok(())
                }
                DeploySummary::PlanSkippedOnly => {
                    log_deployment_status(
                        "no changes required",
                        "[UP-TO-DATE]".cyan().to_string().as_str(),
                    );
                    log_environment_setup_status(
                        "requested entries already exist",
                        "[SKIPPED]".yellow().to_string().as_str(),
                    );
                    Ok(())
                }
                DeploySummary::StagingOk => {
                    log_finished_ok("staging");
                    Ok(())
                }
                DeploySummary::DeployOk(post_deploy) => {
                    log_finished_ok("deploying");
                    logged_post_deploy_result(post_deploy)
                }
                DeploySummary::DeployUpToDate(post_deploy_result) => {
                    log_deployment_status(
                        "no changes required",
                        "[UP-TO-DATE]".cyan().to_string().as_str(),
                    );
                    logged_post_deploy_result(post_deploy_result)
                }
                DeploySummary::DeploySkippedOnly(post_deploy_result) => {
                    log_deployment_status(
                        "no changes required",
                        "[UP-TO-DATE]".cyan().to_string().as_str(),
                    );
                    log_environment_setup_status(
                        "requested entries already exist",
                        "[SKIPPED]".yellow().to_string().as_str(),
                    );
                    logged_post_deploy_result(post_deploy_result)
                }
                DeploySummary::RollbackOk(post_deploy_result) => {
                    log_finished_ok("rollback");
                    logged_post_deploy_result(post_deploy_result)
                }
                DeploySummary::RollbackUpToDate(post_deploy_result) => {
                    log_finished_up_to_date(
                        "rollback planning, no changes are required for the environment",
                    );
                    logged_post_deploy_result(post_deploy_result)
                }
            },
            Err(err) => match err {
                DeployError::Cancelled => {
                    log_warn_action("Cancelled", "deploying");
                    Err(anyhow!(NonSuccessfulExit))
                }
                DeployError::BuildError(err) => {
                    logged_failed_to(err, "build application for deployment")
                }
                DeployError::PrepareError(err) => logged_failed_to(err, "prepare deployment"),
                DeployError::PlanError(err) => logged_failed_to(err, "plan"),
                DeployError::EnvironmentCheckError(err) => {
                    logged_failed_to(err, "check environment")
                }
                DeployError::StagingError(err) => logged_failed_to(err, "stage"),
                DeployError::DeployError(err) => logged_failed_to(err, "deploy"),
                DeployError::RollbackError(err) => {
                    log_failed_to("rollback");
                    Err(err)
                }
            },
        };
        if outcome.is_ok() {
            self.ctx
                .log_handler()
                .log_output(crate::model::deploy::DeployResultView { deployed: true })?;
        }
        outcome
    }

    pub async fn cmd_custom_command(&self, command: Vec<String>) -> anyhow::Result<()> {
        if command.len() != 1 {
            bail!(
                "Expected exactly one custom subcommand, got: {}",
                command.join(" ").log_color_error_highlight()
            );
        }

        let command = command[0].strip_prefix(":").unwrap_or(&command[0]);

        let app_ctx = self.ctx.app_context_lock().await;
        let app_ctx = app_ctx.some_or_err()?;
        if let Err(error) = app_ctx
            .custom_command(
                &BuildConfig::new(),
                command,
                self.ctx.cancellation().token(),
            )
            .await
        {
            match error {
                CustomCommandError::CommandNotFound => {
                    logln("");
                    log_error(format!(
                        "Request command app command {} not found!",
                        command.log_color_error_highlight()
                    ));
                    logln("");

                    app_ctx.log_dynamic_help(&DynamicHelpSections::show_custom_commands(
                        builtin_exec_subcommands(),
                    ))?;

                    logln(
                        "Available builtin commands:"
                            .log_color_help_group()
                            .to_string(),
                    );
                    let app_subcommands = builtin_exec_subcommands();
                    for subcommand in &app_subcommands {
                        logln(format!("  {}", subcommand.bold()));
                    }
                    logln("");

                    bail!(NonSuccessfulExit)
                }
                CustomCommandError::CommandError { error } => {
                    bail!(
                        "Command {} failed: {error}",
                        command.log_color_error_highlight()
                    )
                }
            }
        }

        Ok(())
    }

    pub async fn cmd_update_agents(
        &self,
        component_names: Vec<ComponentName>,
        update_mode: AgentUpdateMode,
        await_update: bool,
        disable_wakeup: bool,
    ) -> anyhow::Result<()> {
        self.must_select_components(component_names, &ApplicationComponentSelectMode::All)
            .await?;

        let components = self.components_for_deploy_args().await?;
        self.ctx
            .component_handler()
            .update_agents_by_components(&components, update_mode, await_update, disable_wakeup)
            .await?;

        Ok(())
    }

    pub async fn cmd_redeploy_agents(
        &self,
        component_names: Vec<ComponentName>,
    ) -> anyhow::Result<()> {
        self.must_select_components(component_names, &ApplicationComponentSelectMode::All)
            .await?;

        let components = self.components_for_deploy_args().await?;
        self.ctx
            .component_handler()
            .redeploy_agents_by_components(&components)
            .await?;

        Ok(())
    }

    pub fn cmd_templates(&self, filter: Option<String>) -> anyhow::Result<()> {
        let templates = match filter {
            Some(filter) => {
                if let Some(language) = GuestLanguage::from_string(filter.clone()) {
                    self.ctx
                        .app_template_repo()?
                        .search_agent_templates(Some(language), None)
                } else {
                    self.ctx
                        .app_template_repo()?
                        .search_agent_templates(None, Some(&filter))
                }
            }
            None => self
                .ctx
                .app_template_repo()?
                .search_agent_templates(None, None),
        };

        let templates: Vec<TemplateDescription> = templates
            .into_values()
            .flat_map(|templates| templates.into_values())
            .map(|template| template.0.to_description())
            .collect();

        self.ctx
            .log_handler()
            .log_output(TemplateListView { templates })?;

        Ok(())
    }

    pub async fn cmd_list_agent_types(&self) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;

        let agent_types = self.list_agent_types(&environment).await?;

        self.ctx
            .log_handler()
            .log_output(AgentTypeListView { agent_types })?;

        Ok(())
    }

    pub async fn cmd_get_agent_type(&self, agent_type_name: AgentTypeName) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;

        let Some(agent_type) = self
            .get_agent_type_by_name(&environment, agent_type_name.0.as_str())
            .await?
        else {
            log_error(format!(
                "Agent type {} not found",
                agent_type_name.0.log_color_highlight()
            ));
            bail!(NonSuccessfulExit);
        };

        self.ctx
            .log_handler()
            .log_output(AgentTypeView::new(&agent_type, true))?;

        Ok(())
    }

    pub async fn list_agent_types(
        &self,
        environment: &ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<Vec<DeployedRegisteredAgentType>> {
        environment
            .with_current_deployment_revision_or_default_warn(
                |current_deployment_revision| async move {
                    Ok(self
                        .ctx
                        .golem_clients()
                        .await?
                        .environment
                        .list_deployment_agent_types(
                            &environment.environment_id.0,
                            current_deployment_revision.into(),
                        )
                        .await
                        .map_service_error()?
                        .values)
                },
            )
            .await
    }

    pub async fn get_agent_type_by_name(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        agent_type_name: &str,
    ) -> anyhow::Result<Option<DeployedRegisteredAgentType>> {
        environment
            .with_current_deployment_revision_or_default_warn(
                |current_deployment_revision| async move {
                    Ok(self
                        .ctx
                        .golem_clients()
                        .await?
                        .environment
                        .get_deployment_agent_type(
                            &environment.environment_id.0,
                            current_deployment_revision.into(),
                            agent_type_name,
                        )
                        .await
                        .map_service_error_not_found_as_opt()?)
                },
            )
            .await
    }

    async fn deploy_by_version(
        &self,
        version: String,
        plan: bool,
        full_diff: bool,
        post_deploy_args: PostDeployArgs,
    ) -> DeployResult {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await
            .map_err(DeployError::PrepareError)?;

        let _ = environment
            .current_deployment_or_err()
            .map_err(DeployError::PrepareError)?;

        let clients = self
            .ctx
            .golem_clients()
            .await
            .map_err(DeployError::PrepareError)?;

        let deployments = clients
            .environment
            .list_deployments(&environment.environment_id.0, Some(&version))
            .await
            .map_service_error()
            .map_err(|err| DeployError::PrepareError(err.into()))?
            .values;

        if deployments.is_empty() {
            log_error(format!(
                "Deployment with version {} not found!",
                version.log_color_error_highlight()
            ));
            self.safe_show_available_deployments(&environment).await;
            return Err(DeployError::PrepareError(anyhow!(NonSuccessfulExit)));
        } else if deployments.len() > 1 {
            log_error(format!(
                "Multiple deployment found with version {}, use deployment revision instead!",
                version.log_color_error_highlight()
            ));
            log_text_view(&DeploymentListView { deployments });
            return Err(DeployError::PrepareError(anyhow!(NonSuccessfulExit)));
        }

        self.deploy_by_revision(
            deployments
                .first()
                .map(|d| d.revision)
                .expect("No deployments"),
            plan,
            full_diff,
            post_deploy_args,
        )
        .await
    }

    async fn deploy_by_revision(
        &self,
        target_revision: DeploymentRevision,
        plan: bool,
        full_diff: bool,
        post_deploy_args: PostDeployArgs,
    ) -> DeployResult {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::ManifestOnly)
            .await
            .map_err(DeployError::PrepareError)?;

        let Some(rollback_diff) = self
            .prepare_rollback(environment.clone(), target_revision, full_diff)
            .await
            .map_err(DeployError::PrepareError)?
        else {
            return {
                if plan {
                    Ok(DeploySummary::PlanUpToDate)
                } else {
                    Ok(DeploySummary::RollbackUpToDate(
                        self.apply_post_deploy_args(
                            &environment.environment_id,
                            environment
                                .server_environment
                                .current_deployment
                                .as_ref()
                                .map(|d| d.deployment_revision),
                            &post_deploy_args,
                        )
                        .await,
                    ))
                }
            };
        };

        if plan {
            return Ok(DeploySummary::PlanOk);
        }

        if !self
            .ctx
            .interactive_handler()
            .confirm_deploy_by_plan(
                &rollback_diff.environment.application_name,
                &rollback_diff.environment.environment_name,
                &self.ctx.selected_server_description(),
            )
            .map_err(DeployError::PrepareError)?
        {
            return Err(DeployError::Cancelled);
        }

        self.ctx
            .environment_handler()
            .ensure_environment_deployment_options(&environment)
            .await
            .map_err(DeployError::EnvironmentCheckError)?;

        let current_deployment = self
            .rollback_environment(&rollback_diff)
            .await
            .map_err(DeployError::DeployError)?;

        Ok(DeploySummary::RollbackOk(
            self.apply_post_deploy_args(
                &current_deployment.environment_id,
                Some(current_deployment.revision),
                &post_deploy_args,
            )
            .await,
        ))
    }

    pub async fn deploy(&self, config: DeployConfig) -> DeployResult {
        let allow_incompatible_changes_fallback = config
            .post_deploy_args
            .allow_incompatible_changes(self.ctx.deploy_args());

        let package_preparation = {
            let app_ctx = self.ctx.app_context_lock().await;
            app_ctx
                .some_or_err()
                .map_err(DeployError::PrepareError)?
                .package_preparation()
                .cloned()
        };
        if let Some(packages) = &package_preparation {
            packages
                .validate_inputs()
                .map_err(DeployError::PrepareError)?;
        }

        let build_config = {
            let mut build_config = BuildConfig::new().with_skip_up_to_date_checks(
                config
                    .force_build
                    .as_ref()
                    .map(|f| f.force_build)
                    .unwrap_or(false),
            );

            if let Some(repl_bridge_sdk_target) = config.repl_bridge_sdk_target {
                let app_ctx = self.ctx.app_context_lock().await;
                let app_ctx = app_ctx.some_or_err().map_err(DeployError::PrepareError)?;
                build_config = build_config.with_repl_bridge_sdk_target(
                    app_ctx.new_repl_bridge_sdk_target(repl_bridge_sdk_target),
                );
            }

            build_config
        };

        if !config.skip_build {
            self.must_select_components(vec![], &ApplicationComponentSelectMode::All)
                .await
                .map_err(DeployError::BuildError)?;
            self.inspect_build_requirements(&build_config)
                .await
                .map_err(DeployError::BuildError)?;
        }
        let operation = self
            .ctx
            .start_application_operation()
            .await
            .map_err(DeployError::BuildError)?;
        self.ctx
            .reload_application()
            .await
            .map_err(DeployError::BuildError)?;
        if !config.skip_build {
            self.must_select_components(vec![], &ApplicationComponentSelectMode::All)
                .await
                .map_err(DeployError::BuildError)?;
            self.inspect_build_requirements(&build_config)
                .await
                .map_err(DeployError::BuildError)?;
        }

        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::ManifestOnly)
            .await
            .map_err(DeployError::PrepareError)?;

        let mut tool_middleware_grant_plan = self
            .plan_tool_middleware_grant_reconciliation(&environment, None)
            .await
            .map_err(DeployError::PrepareError)?;

        let native_tool_names = self
            .native_tool_names(&environment)
            .await
            .map_err(DeployError::PrepareError)?;
        let native_default_tools = self
            .default_tools_with_a_native_tool(&native_tool_names)
            .await
            .map_err(DeployError::PrepareError)?;
        self.reject_mcp_tools_named_like_default_tools(&environment, &native_tool_names)
            .await
            .map_err(DeployError::PrepareError)?;

        let mut tool_grant_plan = self
            .plan_tool_grant_reconciliation(&environment, Some(&native_default_tools), None)
            .await
            .map_err(DeployError::PrepareError)?;
        let default_tool_references = self
            .default_tool_grant_references(&native_default_tools)
            .await
            .map_err(DeployError::PrepareError)?;
        if config.stage || config.plan {
            tool_grant_plan.reuse_grants_in_other_reference_mode(
                default_tool_references
                    .iter()
                    .map(|(_, reference)| reference),
            );
        }
        let default_tools_to_grant =
            default_tools_to_grant(&tool_grant_plan, &default_tool_references);
        let requires_access_changes = tool_grant_plan.requires_access_changes()
            || tool_middleware_grant_plan.requires_access_changes();
        let has_tool_grant_changes =
            tool_grant_plan.has_changes() || tool_middleware_grant_plan.has_changes();
        let grant_execution = grant_execution_decision(
            config.stage,
            config.plan,
            requires_access_changes,
            has_tool_grant_changes,
        );
        if tool_middleware_grant_plan.has_changes() {
            log_action(
                "Planning",
                "environment tool middleware grant reconciliation",
            );
            let _indent = self.ctx.log_handler().decorated_indent_primary();
            log_preformatted(format!(
                "create: {}, update reference: {}, delete automatic: {}, retain administrator-managed: {}, retain protected: {}",
                tool_middleware_grant_plan.creations.len(),
                tool_middleware_grant_plan.updates.len(),
                tool_middleware_grant_plan.deletions.len(),
                tool_middleware_grant_plan.retained_manual.len(),
                tool_middleware_grant_plan.retained_protected.len(),
            ));
        }
        if !tool_grant_plan.view.entries.is_empty() && (!config.stage || requires_access_changes) {
            log_action("Planning", "environment tool grant reconciliation");
            let _indent = self.ctx.log_handler().decorated_indent_primary();
            self.ctx
                .log_handler()
                .log_output(tool_grant_plan.view.clone())
                .map_err(DeployError::PrepareError)?;
            for name in &default_tools_to_grant {
                log_action(
                    "Including",
                    format!(
                        "default tool {}, which needs the grant above. To deploy without the tool, leave it out of {} for the environment in the application manifest.",
                        name.as_str().log_color_highlight(),
                        "tools.defaults".log_color_highlight()
                    ),
                );
            }
        }
        if grant_execution == GrantExecutionDecision::RejectStage {
            return Err(DeployError::PrepareError(anyhow!(
                "Cannot stage this deployment because it requires environment tool or tool middleware grant changes; run a normal deployment to reconcile grants"
            )));
        }
        if !config.stage {
            self.validate_tool_middleware_grant_reconciliation(
                &environment,
                &tool_middleware_grant_plan,
            )
            .await
            .map_err(DeployError::PrepareError)?;
            if let Err(error) = self
                .validate_tool_grant_reconciliation(&environment, &tool_grant_plan)
                .await
            {
                for name in &default_tools_to_grant {
                    log_warn(format!(
                        "The grant plan has the default tool {}. If the server does not have the release of this tool, leave the tool out of {} for the environment in the application manifest.",
                        name.as_str().log_color_highlight(),
                        "tools.defaults".log_color_highlight()
                    ));
                }
                return Err(DeployError::PrepareError(error));
            }
        }
        if grant_execution == GrantExecutionDecision::StopAfterPlan {
            log_warn_action(
                "Planning stopped",
                "the remaining build and deployment diff require the environment tool grant changes above; --plan does not apply them. Run the deployment without --plan to commit the grant setup and continue planning",
            );
            return Ok(DeploySummary::PlanOk);
        }
        if grant_execution == GrantExecutionDecision::ConfirmApply {
            if !self
                .ctx
                .interactive_handler()
                .confirm_tool_grant_plan_apply()
                .map_err(DeployError::PrepareError)?
            {
                return Err(DeployError::Cancelled);
            }
            self.apply_tool_middleware_grant_reconciliation(
                &environment,
                &mut tool_middleware_grant_plan,
            )
            .await
            .map_err(DeployError::PrepareError)?;
            self.apply_tool_grant_reconciliation(&environment, &mut tool_grant_plan)
                .await
                .map_err(DeployError::PrepareError)?;
        }

        if !config.skip_build {
            self.build_with_resolved_tool_grants(
                &build_config,
                vec![],
                &ApplicationComponentSelectMode::All,
                &tool_grant_plan.resolved_grants,
                &tool_middleware_grant_plan.resolved,
            )
            .await
            .map_err(DeployError::BuildError)?;
        } else {
            self.prepare_packages()
                .await
                .map_err(DeployError::BuildError)?;
        }

        let Some((deploy_diff, deployment_version)) = self
            .prepare_deployment(
                environment.clone(),
                &tool_grant_plan.resolved_grants,
                &tool_middleware_grant_plan.resolved,
                config.full_diff,
                config.stage,
            )
            .await
            .map_err(DeployError::PrepareError)?
        else {
            drop(operation);
            return {
                if config.plan {
                    Ok(if has_tool_grant_changes {
                        DeploySummary::PlanOk
                    } else {
                        DeploySummary::PlanUpToDate
                    })
                } else {
                    Ok(DeploySummary::DeployUpToDate(
                        self.apply_post_deploy_args(
                            &environment.environment_id,
                            environment
                                .server_environment
                                .current_deployment
                                .as_ref()
                                .map(|d| d.deployment_revision),
                            &config.post_deploy_args,
                        )
                        .await,
                    ))
                }
            };
        };

        if config.plan {
            return Ok(if has_tool_grant_changes || deploy_diff.has_apply_work() {
                DeploySummary::PlanOk
            } else if deploy_diff.has_environment_setup_entries_skipped_already_exists() {
                DeploySummary::PlanSkippedOnly
            } else {
                DeploySummary::PlanUpToDate
            });
        }

        let has_environment_setup_skipped =
            deploy_diff.has_environment_setup_entries_skipped_already_exists();

        if !deploy_diff.has_apply_work() {
            drop(operation);
            return Ok(if has_environment_setup_skipped {
                DeploySummary::DeploySkippedOnly(
                    self.apply_post_deploy_args(
                        &environment.environment_id,
                        environment
                            .server_environment
                            .current_deployment
                            .as_ref()
                            .map(|d| d.deployment_revision),
                        &config.post_deploy_args,
                    )
                    .await,
                )
            } else {
                DeploySummary::DeployUpToDate(
                    self.apply_post_deploy_args(
                        &environment.environment_id,
                        environment
                            .server_environment
                            .current_deployment
                            .as_ref()
                            .map(|d| d.deployment_revision),
                        &config.post_deploy_args,
                    )
                    .await,
                )
            });
        }

        if !self
            .ctx
            .interactive_handler()
            .confirm_deploy_by_plan(
                &deploy_diff.environment.application_name,
                &deploy_diff.environment.environment_name,
                &self.ctx.selected_server_description(),
            )
            .map_err(DeployError::PrepareError)?
        {
            return Err(DeployError::Cancelled);
        }

        self.ctx
            .environment_handler()
            .ensure_environment_deployment_options(&environment)
            .await
            .map_err(DeployError::EnvironmentCheckError)?;

        self.apply_changes_to_stage(
            config.approve_staging_steps,
            allow_incompatible_changes_fallback,
            &deploy_diff,
        )
        .await
        .map_err(DeployError::StagingError)?;
        drop(operation);
        if config.stage {
            return Ok(DeploySummary::StagingOk);
        }

        let current_deployment = self
            .apply_staged_changes_to_environment(
                &deploy_diff,
                deployment_version,
                allow_incompatible_changes_fallback,
            )
            .await
            .map_err(DeployError::DeployError)?;

        Ok(DeploySummary::DeployOk(
            self.apply_post_deploy_args(
                &current_deployment.environment_id,
                Some(current_deployment.revision),
                &config.post_deploy_args,
            )
            .await,
        ))
    }

    async fn prepare_deployment(
        &self,
        environment: ResolvedEnvironmentIdentity,
        resolved_tool_grants: &ResolvedToolGrants,
        resolved_tool_middleware_grants: &ResolvedToolMiddlewareGrants,
        full_diff: bool,
        stage_only: bool,
    ) -> anyhow::Result<Option<(DeployDiff, DeploymentVersion)>> {
        log_action("Preparing", "deployment");
        let _indent = LogIndent::new();

        // Ambient tools are registry-owned input. Resolve them before local validation and
        // hashing; planning remains read-only.
        let deployment_plan = self
            .ctx
            .golem_clients()
            .await?
            .environment
            .get_environment_deployment_plan(&environment.environment_id.0)
            .await
            .map_service_error()?;

        let deploy_quick_diff = self
            .deploy_quick_diff(
                environment,
                resolved_tool_grants,
                resolved_tool_middleware_grants,
                &deployment_plan,
            )
            .await?;

        debug!("deploy_quick_diff: {:#?}", deploy_quick_diff);

        let deployment_is_up_to_date = deploy_quick_diff.is_deployment_up_to_date();

        let deploy_diff = self.deploy_diff(deploy_quick_diff, deployment_plan).await?;
        debug!("deploy_diff: {:#?}", deploy_diff);

        let environment_setup = if deployment_is_up_to_date {
            let plan = self.build_environment_setup_plan(&deploy_diff).await?;
            if !plan.display.has_entries_to_apply()
                && !plan.display.has_entries_skipped_already_exists()
                && deploy_diff.tool_publication_plan.is_empty()
            {
                return Ok(None);
            }
            Some(plan)
        } else {
            None
        };

        let deploy_diff = self
            .detailed_deploy_diff(deploy_diff, full_diff, environment_setup)
            .await?;
        debug!("detailed deploy_diff: {:#?}", deploy_diff);

        if deployment_is_up_to_date
            && !deploy_diff.has_environment_setup_work()
            && deploy_diff.tool_publication_plan.is_empty()
        {
            return Ok(None);
        }

        let mut component_upload_sizes = BTreeMap::new();
        if deploy_diff.has_apply_work()
            && let Some(diff_stage) = &deploy_diff.diff_stage
        {
            for (name, change) in &diff_stage.components {
                let component_diff = match change {
                    diff::BTreeMapDiffValue::Create => None,
                    diff::BTreeMapDiffValue::Update(diff) => Some(diff),
                    diff::BTreeMapDiffValue::Delete => continue,
                };
                let component_name = ComponentName(name.clone());
                let stager = ComponentStager::new(
                    self.ctx.file_download_client().clone(),
                    deploy_diff.deployable_manifest_component(&component_name),
                    HashMap::new(),
                    component_diff,
                )?;
                if let Some(size) = stager
                    .upload_size(&deploy_diff.file_sizes[&component_name])
                    .await
                    .with_context(|| {
                        format!("Failed to calculate upload sizes for component {name}")
                    })?
                {
                    component_upload_sizes.insert(name.clone(), size);
                }
            }
        }
        let upload_sizes = UploadSizes::from(component_upload_sizes);

        let deployment_version = self.compute_deploy_version().await?;

        let (stage_is_same_as_current, deploy_diff) = {
            log_action("Diffing", "");
            let _indent = self.ctx.log_handler().decorated_indent_primary();

            let unified_diffs = deploy_diff.unified_diffs(self.ctx.masking_config(), full_diff)?;
            let stage_is_same_as_current = deploy_diff.is_stage_same_as_current();

            log_action(
                "Comparing",
                format!(
                    "staging area with current deployment (tool publications excluded): {}",
                    if stage_is_same_as_current {
                        "SAME".green()
                    } else {
                        "DIFFERENT".yellow()
                    }
                ),
            );

            if !stage_is_same_as_current {
                match &unified_diffs.display_diff_stage {
                    Some(diff) => {
                        log_action("Diffing", "with staging area");
                        let _indent = self.ctx.log_handler().decorated_indent_secondary();
                        log_unified_diff(diff);
                    }
                    None => {
                        log_skipping_up_to_date("diffing with staging area");
                    }
                }
            }

            {
                if stage_is_same_as_current {
                    log_action("Diffing", "with staging area and current deployment");
                } else {
                    log_action("Diffing", "with current deployment");
                }

                if deploy_diff.has_deployment_request_changes() || full_diff {
                    let _indent = self.ctx.log_handler().decorated_indent_secondary();
                    log_unified_diff(&unified_diffs.display_diff);
                }

                if let Some(report) = &unified_diffs.environment_setup_report {
                    logln("");
                    log_action("Checking", "environment setup against current environment");
                    let _indent = self.ctx.log_handler().decorated_indent_secondary();
                    log_preformatted(report);
                }
            }

            (stage_is_same_as_current, deploy_diff)
        };

        {
            log_action("Planning", "");
            let _indent = self.ctx.log_handler().decorated_indent_primary();

            if !stage_is_same_as_current {
                match &deploy_diff.diff_stage {
                    Some(diff_stage) => {
                        log_action("Planned", "changes to be applied to the staging area:");
                        let _indent = self.ctx.log_handler().decorated_indent_secondary();
                        self.ctx.log_handler().log_output(diff_stage.clone())?
                    }
                    None => log_skipping_up_to_date("planning changes for staging area"),
                }
            }

            {
                if stage_is_same_as_current && deploy_diff.has_environment_setup_entries_to_apply()
                {
                    log_action(
                        "Planned",
                        "changes to be applied to the staging area and to the environment:",
                    );
                } else if deploy_diff.has_environment_setup_entries_skipped_already_exists()
                    && !deploy_diff.has_deployment_request_changes()
                {
                    log_action(
                        "Planned",
                        "requested environment setup entries already exist:",
                    );
                } else {
                    log_action("Planned", "changes to be applied to the environment:");
                }
                if deploy_diff.has_deployment_request_changes()
                    || !deploy_diff.tool_publication_plan.is_empty()
                    || deploy_diff.environment_setup.is_some()
                {
                    let _indent = self.ctx.log_handler().decorated_indent_secondary();
                    self.ctx.log_handler().log_output(DeployPlanView {
                        deployment_diff: &deploy_diff.diff,
                        tool_publications: &deploy_diff.tool_publication_plan,
                        environment_setup: deploy_diff.environment_setup.as_ref(),
                        upload_sizes: &upload_sizes,
                    })?;
                }
                if deploy_diff.has_deployment_request_changes() && !deployment_version.0.is_empty()
                {
                    log_action(
                        "Deployment version",
                        deployment_version.0.log_color_highlight().to_string(),
                    );
                }
            }
        }

        if deploy_diff.tool_publication_plan.has_conflicts() {
            bail!("Tool publication plan contains conflicts");
        }

        // A run that only stages does not deploy, so the server does not check its version.
        if !stage_only && deploy_diff.has_apply_work() {
            self.reject_existing_deployment_version(&deploy_diff.environment, &deployment_version)
                .await?;
        }

        Ok(Some((deploy_diff, deployment_version)))
    }

    async fn deploy_quick_diff(
        &self,
        environment: ResolvedEnvironmentIdentity,
        resolved_tool_grants: &ResolvedToolGrants,
        resolved_tool_middleware_grants: &ResolvedToolMiddlewareGrants,
        deployment_plan: &golem_common::model::deployment::DeploymentPlan,
    ) -> anyhow::Result<DeployQuickDiff> {
        let ResolvedManifestComponentsAndTools {
            components,
            remote_tools,
            tools_to_publish,
            environment_tool_middleware_bindings: dynamic_environment_bindings,
            agent_tool_middleware_bindings: dynamic_agent_bindings,
        } = self
            .ctx
            .component_handler()
            .resolve_manifest_components_and_tools(
                &environment,
                resolved_tool_grants,
                &deployment_plan.ambient_tools,
            )
            .await?;

        let remote_tool_middlewares = self
            .resolve_remote_tool_middlewares(&environment, resolved_tool_middleware_grants)
            .await?;
        let (published_tool_middlewares, universal_tool_middlewares, tool_compatibility_mode) = {
            let app_ctx = self.ctx.app_context_lock().await;
            let app = app_ctx.some_or_err()?.application();
            (
                app.selected_published_tool_middlewares()
                    .map(ToolMiddlewareName::try_from)
                    .collect::<Result<BTreeSet<_>, _>>()
                    .map_err(anyhow::Error::msg)?,
                app.universal_tool_middleware()
                    .map_err(anyhow::Error::msg)?,
                app.tool_compatibility_mode(),
            )
        };
        if !published_tool_middlewares.is_empty() {
            let publications = published_tool_middlewares
                .iter()
                .map(|name| {
                    let definition = components
                        .values()
                        .flat_map(|component| &component.tool_middlewares)
                        .find(|definition| definition.name == name.as_str())
                        .with_context(|| {
                            format!("Published tool middleware '{name}' has no local definition")
                        })?;
                    Ok(ToolMiddlewarePublication {
                        name: name.clone(),
                        definition: definition.clone(),
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let publication_plan = self
                .ctx
                .golem_clients()
                .await?
                .environment_tool_middleware_grants
                .validate_environment_tool_middlewares(
                    &environment.environment_id.0,
                    &EnvironmentToolMiddlewareValidation {
                        grant_reconciliation: EnvironmentToolMiddlewareGrantReconciliation {
                            creations: Vec::new(),
                            deletions: Vec::new(),
                        },
                        publications,
                    },
                )
                .await
                .map_service_error()?
                .publication_plan;
            log_action("Planning", "tool middleware publications");
            for entry in &publication_plan {
                log_preformatted(render_tool_middleware_publication_plan_entry(entry));
            }
            if publication_plan.iter().any(|entry| matches!(entry.action, golem_common::model::tool_middleware_release::ToolMiddlewarePublicationPlanAction::Conflict)) {
                bail!("Tool middleware publication plan contains conflicts");
            }
        }

        let deployable_manifest_http_api_deployments = self
            .ctx
            .api_deployment_handler()
            .deployable_manifest_api_deployments(&environment.environment_name)
            .await?;

        let deployable_manifest_mcp_deployments = self
            .ctx
            .api_deployment_handler()
            .deployable_manifest_mcp_deployments(&environment.environment_name)
            .await?;

        let deployable_manifest_mcp_imports = self
            .ctx
            .api_deployment_handler()
            .deployable_manifest_mcp_imports(&environment.environment_name)
            .await?
            .into_iter()
            .enumerate()
            .map(|(index, import)| resolve_mcp_import_env_vars(import, index))
            .collect::<anyhow::Result<Vec<_>>>()?;

        let mut file_sizes = BTreeMap::new();
        let diffable_local_components = {
            let component_handler = self.ctx.component_handler();
            let wasm_hashes = components
                .iter()
                .map(|(component_name, properties)| {
                    Ok((
                        component_name.clone(),
                        component_handler.component_wasm_hash(component_name, properties)?,
                    ))
                })
                .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
            let mut diffable_components = BTreeMap::<String, diff::HashOf<diff::Component>>::new();
            // A processor component comes before the components that install it, because an
            // installation compares the deployment hash of the whole processor component.
            let mut component_hashes = BTreeMap::<ComponentName, diff::Hash>::new();
            for component_name in processor_staging_order(&components)? {
                let (diffable_component, component_file_sizes) = component_handler
                    .diffable_local_component(
                        &environment,
                        component_name,
                        &components[component_name],
                        &wasm_hashes,
                        &component_hashes,
                    )
                    .await?;
                file_sizes.insert(component_name.clone(), component_file_sizes);
                let diffable_component: diff::HashOf<diff::Component> = diffable_component.into();
                component_hashes.insert(component_name.clone(), diffable_component.hash()?);
                diffable_components.insert(component_name.0.clone(), diffable_component);
            }
            diffable_components
        };

        let diffable_local_http_api_deployments = {
            let mut diffable_local_http_api_deployments =
                BTreeMap::<String, diff::HashOf<diff::HttpApiDeployment>>::new();
            for (domain, http_api_deployment) in &deployable_manifest_http_api_deployments {
                let agents = http_api_deployment
                    .agents
                    .iter()
                    .map(|(k, v)| (k.0.clone(), v.to_diffable()))
                    .collect();

                diffable_local_http_api_deployments.insert(
                    domain.0.clone(),
                    diff::HttpApiDeployment {
                        scheme: http_api_deployment.scheme,
                        webhooks_prefix: http_api_deployment.webhooks_prefix.clone(),
                        openapi_endpoint_prefix: http_api_deployment.openapi_prefix.clone(),
                        agents,
                    }
                    .into(),
                );
            }
            diffable_local_http_api_deployments
        };

        let diffable_local_mcp_deployments = {
            let mut diffable_local_mcp_deployments =
                BTreeMap::<String, diff::HashOf<diff::McpDeployment>>::new();
            for (domain, mcp_deployment) in &deployable_manifest_mcp_deployments {
                let agents = mcp_deployment
                    .agents
                    .iter()
                    .map(|(k, v)| (k.0.clone(), v.to_diffable()))
                    .collect();
                let tools = mcp_deployment
                    .tools
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_diffable()))
                    .collect();
                diffable_local_mcp_deployments.insert(
                    domain.0.clone(),
                    diff::McpDeployment { agents, tools }.into(),
                );
            }
            diffable_local_mcp_deployments
        };

        let diffable_local_mcp_imports = deployable_manifest_mcp_imports
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, import)| {
                import
                    .into_parts(environment.environment_id)
                    .map(|(descriptor, _)| (index.to_string(), descriptor.into()))
                    .map_err(|err| anyhow::anyhow!("Invalid MCP import at index {index}: {err}"))
            })
            .collect::<anyhow::Result<BTreeMap<_, _>>>()?;

        let (environment_tool_middleware_bindings, agent_tool_middleware_bindings) =
            diff::tool_middleware_binding_inputs(
                &dynamic_environment_bindings,
                &dynamic_agent_bindings,
            );

        let diffable_local_deployment = diff::Deployment {
            components: diffable_local_components,
            http_api_deployments: diffable_local_http_api_deployments,
            mcp_deployments: diffable_local_mcp_deployments,
            mcp_imports: diffable_local_mcp_imports,
            remote_tools: remote_tools.diffable_deployments.clone(),
            published_tools: tools_to_publish.iter().map(ToString::to_string).collect(),
            remote_tool_middleware_deployments: remote_tool_middlewares
                .diffable_deployments
                .clone(),
            published_tool_middlewares: published_tool_middlewares
                .iter()
                .map(ToString::to_string)
                .collect(),
            universal_tool_middlewares,
            tool_compatibility_mode,
            environment_tool_middleware_bindings,
            agent_tool_middleware_bindings,
        };

        let local_deployment_hash = diffable_local_deployment.hash()?;
        let tool_publication_plan = self
            .plan_tool_publications(&environment, &components, tools_to_publish)
            .await?;

        Ok(DeployQuickDiff {
            environment,
            deployable_manifest: DeployableManifest {
                components,
                remote_tools,
                remote_tool_middlewares,
                http_api_deployments: deployable_manifest_http_api_deployments,
                mcp_deployments: deployable_manifest_mcp_deployments,
                mcp_imports: deployable_manifest_mcp_imports,
                environment_tool_middleware_bindings: dynamic_environment_bindings,
                agent_tool_middleware_bindings: dynamic_agent_bindings,
            },
            file_sizes,
            diffable_local_deployment,
            local_deployment_hash,
            tool_publication_plan,
        })
    }

    async fn resolve_remote_tool_middlewares(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        grants: &ResolvedToolMiddlewareGrants,
    ) -> anyhow::Result<RemoteToolMiddlewareDeploymentPlan> {
        let plugin_grants = self
            .ctx
            .environment_handler()
            .plugin_grants(environment)
            .await?;
        let declarations = {
            let app_ctx = self.ctx.app_context_lock().await;
            let app = app_ctx.some_or_err()?.application();
            app.remote_tool_middleware_release_references()
                .map(|(name, reference)| {
                    Ok((
                        name.clone(),
                        reference
                            .to_release_reference()
                            .map_err(anyhow::Error::msg)?,
                        app.resolve_tool_middleware_provision(name, None)?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?
        };
        let renderer = crate::command_handler::template::EnvVarRenderer::new();
        let mut result = RemoteToolMiddlewareDeploymentPlan::default();
        for (name, reference, provision) in declarations {
            let grant = grants.get(&reference).with_context(|| {
                format!("Tool middleware '{name}' has no environment release grant")
            })?;
            let config = renderer.render_json_value(
                &provision
                    .properties
                    .config
                    .unwrap_or_else(|| serde_json::json!({})),
            )?;
            let env = provision
                .properties
                .env
                .iter()
                .map(|(key, value)| Ok((key.clone(), renderer.render_str(value)?)))
                .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
            let plugins = provision
                .properties
                .plugins
                .iter()
                .map(|plugin| {
                    let mut plugin = plugin.clone();
                    plugin.parameters = plugin
                        .parameters
                        .iter()
                        .map(|(key, value)| Ok((key.clone(), renderer.render_str(value)?)))
                        .collect::<anyhow::Result<_>>()?;
                    Ok(plugin)
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let provision = ToolManifestProvisionConfig {
                config: golem_common::model::json::NormalizedJsonValue::new(config),
                env,
                files: provision.properties.files,
                plugins,
            };
            let (deployment, pending) = self
                .ctx
                .component_handler()
                .materialize_remote_tool_middleware_deployment(
                    name.clone(),
                    ToolMiddlewareReleaseReference::ById(ToolMiddlewareReleaseById {
                        release_id: grant.release.id,
                    }),
                    &provision,
                    &plugin_grants,
                )
                .await?;
            result.diffable_deployments.insert(
                name.to_string(),
                diff::RemoteToolMiddlewareDeployment::from_metadata(
                    &grant.release,
                    grant.release_owner.id,
                    grant.release_owner.email.clone(),
                    deployment.provision.clone(),
                )
                .into(),
            );
            result.deployments.insert(name, deployment);
            result.pending_initial_files.extend(pending);
        }
        Ok(result)
    }

    async fn plan_tool_publications(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        components: &BTreeMap<ComponentName, crate::model::component::ComponentDeployProperties>,
        tools_to_publish: BTreeSet<ToolName>,
    ) -> anyhow::Result<ToolPublicationPlan> {
        if tools_to_publish.is_empty() {
            return Ok(ToolPublicationPlan::default());
        }

        let publications = tools_to_publish
            .iter()
            .map(|name| {
                let definition = components
                    .values()
                    .flat_map(|component| &component.tools)
                    .find(|tool| tool.name() == Some(name.as_str()))
                    .ok_or_else(|| anyhow!("Published tool {name} has no local definition"))?;
                Ok(ToolPublication {
                    name: name.clone(),
                    definition: definition.clone(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let result = self
            .ctx
            .golem_clients()
            .await?
            .environment_tool_grants
            .validate_environment_tools(
                &environment.environment_id.0,
                &EnvironmentToolValidation {
                    grant_reconciliation: EnvironmentToolGrantReconciliation {
                        creations: Vec::new(),
                        deletions: Vec::new(),
                    },
                    publications,
                },
            )
            .await
            .map_service_error()?;
        Ok(ToolPublicationPlan::new(
            tools_to_publish,
            result.publication_plan,
        ))
    }

    async fn deploy_diff(
        &self,
        deploy_quick_diff: DeployQuickDiff,
        deployment_plan: golem_common::model::deployment::DeploymentPlan,
    ) -> anyhow::Result<DeployDiff> {
        let clients = self.ctx.golem_clients().await?;

        let current_deployment = match &deploy_quick_diff
            .environment
            .server_environment
            .current_deployment
        {
            Some(current_deployment) => Some(
                clients
                    .environment
                    .get_deployment_summary(
                        &deploy_quick_diff.environment.environment_id.0,
                        current_deployment.deployment_revision.into(),
                    )
                    .await
                    .map_service_error()?,
            ),
            None => None,
        };

        let diffable_current_deployment = current_deployment
            .as_ref()
            .map(|d| d.to_diffable())
            .unwrap_or_default();

        let current_deployment_hash = diffable_current_deployment.hash()?;

        let diffable_staged_deployment = deployment_plan.to_diffable();

        let staged_deployment_hash = diffable_staged_deployment.hash()?;

        let diff = diffable_current_deployment
            .diff_with_new(&deploy_quick_diff.diffable_local_deployment)?
            .unwrap_or_else(DeployDiff::empty_deployment_diff);

        let diff_stage = diffable_staged_deployment
            .diff_with_new(&deploy_quick_diff.diffable_local_deployment)?;

        Ok(DeployDiff {
            environment: deploy_quick_diff.environment,
            deployable_manifest: deploy_quick_diff.deployable_manifest,
            file_sizes: deploy_quick_diff.file_sizes,
            diffable_local_deployment: deploy_quick_diff.diffable_local_deployment,
            local_deployment_hash: deploy_quick_diff.local_deployment_hash,
            current_deployment,
            diffable_current_deployment,
            current_deployment_hash,
            current_agent_types: HashMap::new(),
            staged_deployment: deployment_plan,
            staged_deployment_hash,
            staged_agent_types: HashMap::new(),
            diffable_staged_deployment,
            diff,
            diff_stage,
            environment_setup: None,
            tool_publication_plan: deploy_quick_diff.tool_publication_plan,
        })
    }

    async fn detailed_deploy_diff(
        &self,
        mut deploy_diff: DeployDiff,
        full_diff: bool,
        environment_setup: Option<EnvironmentSetupPlan>,
    ) -> anyhow::Result<DeployDiff> {
        let parallelism = self.ctx.http_parallelism();
        let limiter = Arc::new(tokio::sync::Semaphore::new(parallelism));

        for kind in [DeployDiffKind::Stage, DeployDiffKind::Current] {
            if let Some(details) = self
                .collect_deploy_diff_details(
                    kind,
                    parallelism,
                    limiter.clone(),
                    &deploy_diff,
                    full_diff,
                )
                .await?
            {
                deploy_diff.add_details(kind, details)?;
            }
        }

        deploy_diff.environment_setup = Some(match environment_setup {
            Some(plan) => plan,
            None => self.build_environment_setup_plan(&deploy_diff).await?,
        });

        debug!(
            "diffable_server_staged_deployment hash: {:#?}",
            deploy_diff.diffable_staged_deployment.hash()?
        );

        Ok(deploy_diff)
    }

    async fn build_environment_setup_plan(
        &self,
        deploy_diff: &DeployDiff,
    ) -> anyhow::Result<EnvironmentSetupPlan> {
        let app_ctx = self.ctx.app_context_lock().await;
        let app_ctx = app_ctx.some_or_err()?;

        let raw_agent_secret_defaults = app_ctx
            .application()
            .deployment_agent_secret_defaults(&deploy_diff.environment.environment_name);

        let declarations = deploy_diff
            .deployable_manifest
            .components
            .values()
            .flat_map(|component| &component.agent_types)
            .flat_map(|agent| {
                agent
                    .config
                    .iter()
                    .map(move |config| (&agent.schema, config))
            });
        let declared_secret_value_schemas = collect_declared_secret_value_schemas(declarations)?;
        let declared_secret_paths = declared_secret_value_schemas
            .keys()
            .map(|path| path.0.clone())
            .collect();
        let declared_secret_types = declared_secret_value_schemas
            .iter()
            .map(|(path, schema)| (path.clone(), schema.root.clone()))
            .collect();

        let (agent_secret_defaults, unused_secret_default_paths) =
            materialize_agent_secret_defaults(
                raw_agent_secret_defaults.as_ref(),
                &declared_secret_paths,
            );

        if !unused_secret_default_paths.is_empty() {
            let rendered_unused_secret_default_paths = unused_secret_default_paths
                .iter()
                .map(|path| path.join("."))
                .collect::<Vec<_>>();

            log_warn_action(
                "Ignoring unused secret default paths",
                rendered_unused_secret_default_paths.join(", "),
            );

            if !self
                .ctx
                .interactive_handler()
                .confirm_ignore_unused_agent_secret_defaults(
                    &rendered_unused_secret_default_paths,
                )?
            {
                bail!(NonSuccessfulExit);
            }
        }

        let retry_policy_defaults = app_ctx
            .application()
            .deployment_retry_policy_defaults(&deploy_diff.environment.environment_name);

        let resource_defaults = app_ctx
            .application()
            .resource_definition_defaults(&deploy_diff.environment.environment_name);

        let clients = self.ctx.golem_clients().await?;
        let current_agent_secrets = clients
            .agent_secrets
            .list_environment_agent_secrets(&deploy_diff.environment.environment_id.0)
            .await
            .map_service_error()?
            .values;
        let secret_paths_with_value = current_agent_secrets
            .iter()
            .filter(|secret| secret.has_value)
            .map(|secret| secret.path.clone())
            .collect::<BTreeSet<_>>();
        let agent_secret_defaults = resolve_agent_secret_defaults_without_value(
            agent_secret_defaults,
            &secret_paths_with_value,
            &EnvVarRenderer::new(),
        )?;
        let current_retry_policies = clients
            .retry_policies
            .list_environment_retry_policies(&deploy_diff.environment.environment_id.0)
            .await
            .map_service_error()?
            .values;
        let current_resources = clients
            .resources
            .list_environment_resources(&deploy_diff.environment.environment_id.0)
            .await
            .map_service_error()?
            .values;

        let source_language = preferred_source_language_for_setup(
            &deploy_diff
                .deployable_manifest
                .components
                .iter()
                .map(|(name, component)| (name.0.clone(), component.agent_types.clone()))
                .collect(),
        );

        build_environment_setup_plan(
            self.ctx.masking_config(),
            agent_secret_defaults,
            retry_policy_defaults,
            resource_defaults,
            current_agent_secrets,
            current_retry_policies,
            current_resources,
            &declared_secret_types,
            &declared_secret_value_schemas,
            &source_language,
        )
    }

    async fn plan_tool_grant_reconciliation(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        // The default tools that need no grant; `None` for a run that uses no default tool.
        default_tools_left_out: Option<&BTreeSet<ToolName>>,
        demanded_names: Option<&BTreeSet<ToolName>>,
    ) -> anyhow::Result<ToolGrantReconciliationPlan> {
        let desired = {
            let app_ctx = self.ctx.app_context_lock().await;
            let application = app_ctx.some_or_err()?.application();
            application
                .remote_release_references()
                .filter(|(name, _)| demanded_names.is_none_or(|names| names.contains(*name)))
                .chain(
                    application
                        .default_tool_release_references()
                        .filter(|(name, _)| {
                            default_tools_left_out.is_some_and(|left_out| !left_out.contains(*name))
                        }),
                )
                .map(|(_, reference)| reference.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|reference| reference.to_release_reference().map_err(anyhow::Error::msg))
                .collect::<anyhow::Result<Vec<_>>>()?
        };
        let current = self
            .ctx
            .golem_clients()
            .await?
            .environment_tool_grants
            .list_environment_tool_grants(&environment.environment_id.0)
            .await
            .map_service_error()?
            .values;

        Ok(build_tool_grant_reconciliation_plan(&desired, &current))
    }

    /// The names of the native tools of the server, which the server puts into each deployment.
    /// They are read only for a deployment that needs them: one that selects a default tool,
    /// or one that has an MCP import.
    async fn native_tool_names(
        &self,
        environment: &ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<BTreeSet<ToolName>> {
        let needed = {
            let app_ctx = self.ctx.app_context_lock().await;
            let app = app_ctx.some_or_err()?.application();
            app.default_tool_release_references().next().is_some()
                || app
                    .mcp_imports(app.environment_name())
                    .is_some_and(|imports| !imports.is_empty())
        };
        if !needed {
            return Ok(BTreeSet::new());
        }

        Ok(self
            .ctx
            .golem_clients()
            .await?
            .environment
            .get_environment_deployment_plan(&environment.environment_id.0)
            .await
            .map_service_error()?
            .ambient_tools
            .into_iter()
            .map(|tool| tool.name)
            .collect())
    }

    /// The default tools that this deployment leaves to the server, because the server has a
    /// native tool with the same name. The native tool can be another version of the tool.
    async fn default_tools_with_a_native_tool(
        &self,
        native_tool_names: &BTreeSet<ToolName>,
    ) -> anyhow::Result<BTreeSet<ToolName>> {
        let replaced = {
            let app_ctx = self.ctx.app_context_lock().await;
            app_ctx
                .some_or_err()?
                .application()
                .default_tools_with_a_native_tool(native_tool_names)
        };
        for name in &replaced {
            log_action(
                "Using",
                format!(
                    "the native tool {} of the server in place of the default tool",
                    name.as_str().log_color_highlight()
                ),
            );
        }
        Ok(replaced)
    }

    /// Refuses a deployment in which an MCP import supplies a tool with a reserved name: the
    /// name of a default tool, when the deployment has a tool with that name. That tool would
    /// take the name, and the imported tool would be left out. When the tools of the imports
    /// cannot be read, it refuses a deployment in which an import can supply such a name by
    /// its prefix and filters. This is an early message: the server has the same two rules.
    async fn reject_mcp_tools_named_like_default_tools(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        native_tool_names: &BTreeSet<ToolName>,
    ) -> anyhow::Result<()> {
        let (imports, reserved_names, native_tool_names) = {
            let app_ctx = self.ctx.app_context_lock().await;
            let app = app_ctx.some_or_err()?.application();
            let application_tool_names = app.known_application_tool_names();
            let reserved_names = reserved_default_tool_names(
                app.default_tool_release_references()
                    .map(|(name, _)| name.clone()),
                &application_tool_names,
                native_tool_names,
            );
            // A reserved name is not given as a native name, so that an imported tool with
            // that name stays in the answer and can be found there.
            let native_tool_names = application_tool_names
                .into_iter()
                .filter(|name| {
                    !reserved_names
                        .iter()
                        .any(|reserved| reserved.as_str() == name)
                })
                .collect::<Vec<_>>();
            (
                app.mcp_imports(app.environment_name())
                    .cloned()
                    .unwrap_or_default(),
                reserved_names,
                native_tool_names,
            )
        };
        if imports.is_empty() || reserved_names.is_empty() {
            return Ok(());
        }

        let imports = imports
            .into_iter()
            .enumerate()
            .map(|(index, import)| resolve_mcp_import_env_vars(import.import, index))
            .collect::<anyhow::Result<Vec<_>>>()?;
        // The imports that can supply a reserved name by their prefix and filters. They decide
        // what occurs when the tools of the imports cannot be read.
        let can_supply_reserved_names = golem_mcp_import::tool::imports_that_can_supply(
            &imports,
            reserved_names.iter().map(|name| name.as_str()),
        );
        let resolution = match self
            .ctx
            .golem_clients()
            .await?
            .environment
            .resolve_mcp_imports(
                &environment.environment_id.0,
                &golem_client::model::McpImportResolutionRequest {
                    imports,
                    native_tool_names,
                },
            )
            .await
            .map_service_error()
        {
            Ok(resolution) => resolution,
            Err(error) if can_supply_reserved_names.is_empty() => {
                log_warn(format!(
                    "Could not read the tools of the MCP imports: {error}. No import can supply a tool with the name of a default tool, because of its prefix or its filters, so the deployment continues."
                ));
                return Ok(());
            }
            Err(error) => {
                bail!(
                    "{}. The tools of the MCP imports cannot be read now ({error}), so nothing shows that the import does not supply that tool: give the import a prefix or exclude the name from the import, or deploy again when the imports can be read. A default tool can also be left out of tools.defaults for the environment",
                    can_supply_reserved_names
                        .iter()
                        .map(|(index, name)| format!(
                            "MCP import {index} can supply a tool named '{name}', which is the name of a default tool"
                        ))
                        .collect::<Vec<_>>()
                        .join("; ")
                );
            }
        };

        let clashes = mcp_tools_named_like_default_tools(
            resolution
                .tools
                .iter()
                .filter_map(|tool| tool.definition.name().map(|name| (tool.import_index, name))),
            &reserved_names,
        );
        if clashes.is_empty() {
            return Ok(());
        }
        bail!(
            "{}. The name of a default tool is reserved in a deployment that has a tool with that name, also when that tool is a native tool of the server: give the import a prefix, or exclude the tool from the import. A default tool can also be left out of tools.defaults for the environment",
            clashes
                .iter()
                .map(|(index, name)| format!(
                    "MCP import {index} supplies a tool named '{name}', which is the name of a default tool"
                ))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }

    /// The default tools of the deployment that need a grant, each with its release.
    async fn default_tool_grant_references(
        &self,
        native_default_tools: &BTreeSet<ToolName>,
    ) -> anyhow::Result<Vec<(ToolName, ToolReleaseReference)>> {
        let app_ctx = self.ctx.app_context_lock().await;
        app_ctx
            .some_or_err()?
            .application()
            .default_tool_release_references()
            .filter(|(name, _)| !native_default_tools.contains(*name))
            .map(|(name, release)| {
                let reference = release.to_release_reference().map_err(anyhow::Error::msg)?;
                Ok((name.clone(), reference))
            })
            .collect()
    }

    async fn plan_tool_middleware_grant_reconciliation(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        demanded_names: Option<&BTreeSet<ToolMiddlewareName>>,
    ) -> anyhow::Result<ToolMiddlewareGrantPlan> {
        let desired = {
            let app_ctx = self.ctx.app_context_lock().await;
            app_ctx
                .some_or_err()?
                .application()
                .remote_tool_middleware_release_references()
                .filter(|(name, _)| demanded_names.is_none_or(|names| names.contains(*name)))
                .map(|(_, reference)| reference.to_release_reference().map_err(anyhow::Error::msg))
                .collect::<anyhow::Result<BTreeSet<_>>>()?
                .into_iter()
                .collect::<Vec<_>>()
        };
        let current = self
            .ctx
            .golem_clients()
            .await?
            .environment_tool_middleware_grants
            .list_environment_tool_middleware_grants(&environment.environment_id.0)
            .await
            .map_service_error()?
            .values;
        Ok(ToolMiddlewareGrantPlan::build(&desired, &current))
    }

    async fn validate_tool_middleware_grant_reconciliation(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        plan: &ToolMiddlewareGrantPlan,
    ) -> anyhow::Result<()> {
        if plan.has_changes() {
            self.ctx
                .golem_clients()
                .await?
                .environment_tool_middleware_grants
                .validate_environment_tool_middlewares(
                    &environment.environment_id.0,
                    &EnvironmentToolMiddlewareValidation {
                        grant_reconciliation: EnvironmentToolMiddlewareGrantReconciliation {
                            creations: plan
                                .upserts()
                                .cloned()
                                .map(|release| EnvironmentToolMiddlewareGrantCreation {
                                    release,
                                    automatic: true,
                                })
                                .collect(),
                            deletions: plan.deletions.clone(),
                        },
                        publications: Vec::new(),
                    },
                )
                .await
                .map_service_error()?;
        }
        Ok(())
    }

    async fn apply_tool_middleware_grant_reconciliation(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        plan: &mut ToolMiddlewareGrantPlan,
    ) -> anyhow::Result<()> {
        if !plan.has_changes() {
            return Ok(());
        }
        log_action(
            "Applying",
            "environment tool middleware grant setup as a separate committed step",
        );
        let clients = self.ctx.golem_clients().await?;
        for release in plan.upserts().cloned().collect::<Vec<_>>() {
            let grant = clients
                .environment_tool_middleware_grants
                .create_environment_tool_middleware_grant(
                    &environment.environment_id.0,
                    &EnvironmentToolMiddlewareGrantCreation {
                        release: release.clone(),
                        automatic: true,
                    },
                )
                .await
                .map_service_error()?;
            plan.resolved.insert(release, grant);
        }
        for id in &plan.deletions {
            if !plan.resolved.contains_grant(*id) {
                clients
                    .environment_tool_middleware_grants
                    .delete_environment_tool_middleware_grant(
                        &id.0,
                        &EnvironmentToolMiddlewareGrantDeletion { automatic: true },
                    )
                    .await
                    .map_service_error()?;
            }
        }
        log_action(
            "Committed",
            "environment tool middleware grant setup; these changes remain applied if the build or deployment is later cancelled or fails",
        );
        Ok(())
    }

    async fn validate_tool_grant_reconciliation(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        plan: &ToolGrantReconciliationPlan,
    ) -> anyhow::Result<()> {
        if plan.has_changes() {
            self.ctx
                .golem_clients()
                .await?
                .environment_tool_grants
                .validate_environment_tools(
                    &environment.environment_id.0,
                    &EnvironmentToolValidation {
                        grant_reconciliation: EnvironmentToolGrantReconciliation {
                            creations: plan
                                .upserts()
                                .cloned()
                                .map(|release| EnvironmentToolGrantCreation {
                                    release,
                                    automatic: true,
                                })
                                .collect(),
                            deletions: plan.deletions.clone(),
                        },
                        publications: Vec::new(),
                    },
                )
                .await
                .map_service_error()?;
        }
        Ok(())
    }

    async fn apply_tool_grant_reconciliation(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        plan: &mut ToolGrantReconciliationPlan,
    ) -> anyhow::Result<()> {
        log_action(
            "Applying",
            "environment tool grant setup as a separate committed step",
        );
        let clients = self.ctx.golem_clients().await?;
        let upserts = plan.upserts().cloned().collect::<Vec<_>>();
        for release in upserts {
            let grant = clients
                .environment_tool_grants
                .create_environment_tool_grant(
                    &environment.environment_id.0,
                    &EnvironmentToolGrantCreation {
                        release: release.clone(),
                        automatic: true,
                    },
                )
                .await
                .map_service_error()?;
            plan.resolved_grants.insert(release, grant);
        }
        for grant_id in &plan.deletions {
            if plan.resolved_grants.contains_grant(*grant_id) {
                continue;
            }
            clients
                .environment_tool_grants
                .delete_environment_tool_grant(
                    &grant_id.0,
                    &EnvironmentToolGrantDeletion { automatic: true },
                )
                .await
                .map_service_error()?;
        }
        log_action(
            "Committed",
            "environment tool grant setup; these changes remain applied if the build or deployment is later cancelled or fails",
        );
        Ok(())
    }

    async fn collect_deploy_diff_details(
        &self,
        kind: DeployDiffKind,
        parallelism: usize,
        limiter: Arc<tokio::sync::Semaphore>,
        deploy_diff: &DeployDiff,
        full_diff: bool,
    ) -> anyhow::Result<Option<DeployDetails>> {
        let diff = match kind {
            DeployDiffKind::Stage => match deploy_diff.diff_stage.as_ref() {
                Some(diff) => diff,
                None => {
                    return Ok(None);
                }
            },
            DeployDiffKind::Current => &deploy_diff.diff,
        };

        let component_handler = self.ctx.component_handler();
        let http_api_deployment_handler = self.ctx.api_deployment_handler();
        let mcp_deployment_handler = self.ctx.api_deployment_handler();

        let component_names = if full_diff {
            match kind {
                DeployDiffKind::Stage => deploy_diff
                    .staged_deployment
                    .components
                    .iter()
                    .map(|component| component.name.0.clone())
                    .collect::<Vec<_>>(),
                DeployDiffKind::Current => deploy_diff
                    .current_deployment
                    .as_ref()
                    .map(|deployment| {
                        deployment
                            .components
                            .iter()
                            .map(|component| component.name.0.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            }
        } else {
            diff.components
                .iter()
                .filter_map(|(component_name, component_diff)| {
                    match component_diff {
                        diff::BTreeMapDiffValue::Create => None,
                        diff::BTreeMapDiffValue::Update(_) | diff::BTreeMapDiffValue::Delete => {
                            // NOTE: Unlike other entities, for components we also fetch
                            //       details for deletes (not just for updates),
                            //       so we can show agent type diffs too
                            Some(component_name.clone())
                        }
                    }
                })
                .collect::<Vec<_>>()
        };

        let component_details = stream::iter(component_names)
            .map(|component_name| {
                let component_name = ComponentName(component_name);
                let component_identity = deploy_diff.component_identity(kind, &component_name);
                async {
                    let _permit = limiter.acquire().await?;
                    let component = component_handler
                        .get_component_revision_by_id(
                            &component_identity.id,
                            component_identity.revision,
                        )
                        .await?;
                    Ok::<_, anyhow::Error>((component_name, component))
                }
            })
            .buffer_unordered(parallelism)
            .try_collect::<Vec<_>>();

        let http_domains = if full_diff {
            match kind {
                DeployDiffKind::Stage => deploy_diff
                    .staged_deployment
                    .http_api_deployments
                    .iter()
                    .map(|deployment| deployment.domain.0.clone())
                    .collect::<Vec<_>>(),
                DeployDiffKind::Current => deploy_diff
                    .current_deployment
                    .as_ref()
                    .map(|deployment| {
                        deployment
                            .http_api_deployments
                            .iter()
                            .map(|deployment| deployment.domain.0.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            }
        } else {
            diff.http_api_deployments
                .iter()
                .filter_map(
                    |(domain, http_api_deployment_diff)| match http_api_deployment_diff {
                        diff::BTreeMapDiffValue::Create => None,
                        diff::BTreeMapDiffValue::Update(_) | diff::BTreeMapDiffValue::Delete => {
                            Some(domain)
                        }
                    },
                )
                .cloned()
                .collect::<Vec<_>>()
        };

        let http_api_deployment_details = stream::iter(http_domains)
            .map(|domain| {
                let domain = Domain(domain);
                let deployment_identity = deploy_diff.http_api_deployment_identity(kind, &domain);
                async {
                    let _permit = limiter.acquire().await?;
                    let deployment = http_api_deployment_handler
                        .get_http_api_deployment_revision_by_id(
                            &deployment_identity.id,
                            deployment_identity.revision,
                        )
                        .await?;
                    Ok::<_, anyhow::Error>((domain, deployment))
                }
            })
            .buffer_unordered(parallelism)
            .try_collect::<Vec<_>>();

        let mcp_domains = if full_diff {
            match kind {
                DeployDiffKind::Stage => deploy_diff
                    .staged_deployment
                    .mcp_deployments
                    .iter()
                    .map(|deployment| deployment.domain.0.clone())
                    .collect::<Vec<_>>(),
                DeployDiffKind::Current => deploy_diff
                    .current_deployment
                    .as_ref()
                    .map(|deployment| {
                        deployment
                            .mcp_deployments
                            .iter()
                            .map(|deployment| deployment.domain.0.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            }
        } else {
            diff.mcp_deployments
                .iter()
                .filter_map(|(domain, mcp_deployment_diff)| match mcp_deployment_diff {
                    diff::BTreeMapDiffValue::Create => None,
                    diff::BTreeMapDiffValue::Update(_) | diff::BTreeMapDiffValue::Delete => {
                        Some(domain)
                    }
                })
                .cloned()
                .collect::<Vec<_>>()
        };

        let mcp_deployment_details = stream::iter(mcp_domains)
            .map(|domain| {
                let domain = Domain(domain);
                let deployment_identity = deploy_diff.mcp_deployment_identity(kind, &domain);
                async {
                    let _permit = limiter.acquire().await?;
                    let deployment = mcp_deployment_handler
                        .get_mcp_deployment_revision_by_id(
                            &deployment_identity.id,
                            deployment_identity.revision,
                        )
                        .await?;
                    Ok::<_, anyhow::Error>((domain, deployment))
                }
            })
            .buffer_unordered(parallelism)
            .try_collect::<Vec<_>>();

        let (component, http_api_deployment, mcp_deployment) = tokio::try_join!(
            component_details,
            http_api_deployment_details,
            mcp_deployment_details,
        )?;

        Ok(Some(DeployDetails {
            component,
            http_api_deployment,
            mcp_deployment,
        }))
    }

    async fn prepare_rollback(
        &self,
        environment: ResolvedEnvironmentIdentity,
        deployment_revision: DeploymentRevision,
        full_diff: bool,
    ) -> anyhow::Result<Option<RollbackDiff>> {
        log_action("Preparing", "rollback");
        let _indent = self.ctx.log_handler().decorated_indent_primary();

        log_action("Diffing", "current deployment with target revision");

        let rollback_quick_diff = self
            .rollback_quick_diff(environment, deployment_revision)
            .await?;
        debug!("rollback_quick_diff: {:#?}", rollback_quick_diff);

        if rollback_quick_diff.is_target_same_as_current() {
            return Ok(None);
        }

        let rollback_diff = self.rollback_diff(rollback_quick_diff).await?;
        debug!("rollback_diff: {:#?}", rollback_diff);

        let rollback_diff = self
            .detailed_rollback_diff(rollback_diff, full_diff)
            .await?;
        debug!("detailed rollback_diff: {:#?}", rollback_diff);

        let unified_diffs = rollback_diff.unified_diffs(self.ctx.masking_config(), full_diff)?;

        {
            let _indent = self.ctx.log_handler().decorated_indent_secondary();
            log_unified_diff(&unified_diffs.display_diff);
        }

        {
            log_action("Planned", "changes to be applied to the environment:");
            let _indent = self.ctx.log_handler().decorated_indent_secondary();
            self.ctx
                .log_handler()
                .log_output(rollback_diff.diff.clone())?
        }

        Ok(Some(rollback_diff))
    }

    async fn rollback_quick_diff(
        &self,
        environment: ResolvedEnvironmentIdentity,
        deployment_revision: DeploymentRevision,
    ) -> anyhow::Result<RollbackQuickDiff> {
        let clients = self.ctx.golem_clients().await?;
        let current_deployment_meta = environment.current_deployment_or_err()?.clone();

        let Some(target_deployment) = clients
            .environment
            .get_deployment_summary(&environment.environment_id.0, deployment_revision.get())
            .await
            .map_service_error_not_found_as_opt()?
        else {
            let _indent = LogIndent::stash();

            log_error(format!(
                "Deployment revision {} not found",
                deployment_revision.get().to_string().log_color_highlight(),
            ));
            self.show_available_deployments(&environment).await?;
            bail!(NonSuccessfulExit);
        };

        Ok(RollbackQuickDiff {
            environment,
            current_deployment_meta,
            target_deployment,
        })
    }

    async fn rollback_diff(&self, quick_diff: RollbackQuickDiff) -> anyhow::Result<RollbackDiff> {
        let clients = self.ctx.golem_clients().await?;

        let current_deployment = clients
            .environment
            .get_deployment_summary(
                &quick_diff.environment.environment_id.0,
                quick_diff.current_deployment_meta.deployment_revision.get(),
            )
            .await
            .map_service_error()?;

        let diffable_target_deployment = quick_diff.target_deployment.to_diffable();
        let diffable_current_deployment = current_deployment.to_diffable();

        let Some(diff) =
            diffable_target_deployment.diff_with_current(&diffable_current_deployment)?
        else {
            bail!(
                "Illegal state: empty diff between current and target deployment after fetching summaries"
            )
        };

        Ok(RollbackDiff {
            environment: quick_diff.environment,
            current_deployment_meta: quick_diff.current_deployment_meta,
            target_deployment: quick_diff.target_deployment,
            current_deployment,
            diffable_target_deployment,
            diffable_current_deployment,
            current_agent_types: HashMap::new(),
            target_agent_types: HashMap::new(),
            diff,
        })
    }

    async fn detailed_rollback_diff(
        &self,
        mut rollback_diff: RollbackDiff,
        full_diff: bool,
    ) -> anyhow::Result<RollbackDiff> {
        let parallelism = self.ctx.http_parallelism();
        let limiter = Arc::new(tokio::sync::Semaphore::new(parallelism));

        let component_identities = if full_diff {
            rollback_diff
                .target_deployment
                .components
                .iter()
                .map(|component| component.name.0.clone())
                .chain(
                    rollback_diff
                        .current_deployment
                        .components
                        .iter()
                        .map(|component| component.name.0.clone()),
                )
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|component_name| {
                    let component_name = ComponentName(component_name);
                    RollbackEntityDetails {
                        new: rollback_diff
                            .target_deployment
                            .components
                            .iter()
                            .find(|component| component.name == component_name),
                        current: rollback_diff
                            .current_deployment
                            .components
                            .iter()
                            .find(|component| component.name == component_name),
                        name: component_name,
                    }
                })
                .collect::<Vec<_>>()
        } else {
            rollback_diff
                .diff
                .components
                .iter()
                .map(|(component_name, component_diff)| {
                    RollbackEntityDetails::new_identity(
                        ComponentName(component_name.clone()),
                        RollbackDiff::target_component_identity,
                        RollbackDiff::current_component_identity,
                        &rollback_diff,
                        component_diff,
                    )
                })
                .collect::<Vec<_>>()
        };

        let component_details = stream::iter(component_identities)
            .map(|details| {
                let ctx = self.ctx.clone();
                let limiter = limiter.clone();
                async move {
                    let get = async |identity: Option<&DeploymentPlanComponentEntry>| match identity
                    {
                        Some(identity) => {
                            let _permit = limiter.acquire().await?;
                            Ok::<_, anyhow::Error>(Some(
                                ctx.component_handler()
                                    .get_component_revision_by_id(&identity.id, identity.revision)
                                    .await?,
                            ))
                        }
                        None => Ok::<_, anyhow::Error>(None),
                    };

                    Ok::<_, anyhow::Error>(RollbackEntityDetails {
                        name: details.name,
                        new: get(details.new).await?,
                        current: get(details.current).await?,
                    })
                }
            })
            .buffer_unordered(parallelism)
            .try_collect::<Vec<_>>();

        let http_api_deployment_identities = if full_diff {
            rollback_diff
                .target_deployment
                .http_api_deployments
                .iter()
                .map(|deployment| deployment.domain.0.clone())
                .chain(
                    rollback_diff
                        .current_deployment
                        .http_api_deployments
                        .iter()
                        .map(|deployment| deployment.domain.0.clone()),
                )
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|domain| {
                    let domain = Domain(domain);
                    RollbackEntityDetails {
                        new: rollback_diff
                            .target_deployment
                            .http_api_deployments
                            .iter()
                            .find(|deployment| deployment.domain == domain),
                        current: rollback_diff
                            .current_deployment
                            .http_api_deployments
                            .iter()
                            .find(|deployment| deployment.domain == domain),
                        name: domain,
                    }
                })
                .collect::<Vec<_>>()
        } else {
            rollback_diff
                .diff
                .http_api_deployments
                .iter()
                .map(|(domain, http_api_deployment_diff)| {
                    RollbackEntityDetails::new_identity(
                        Domain(domain.clone()),
                        RollbackDiff::target_http_api_deployment_identity,
                        RollbackDiff::current_http_api_deployment_identity,
                        &rollback_diff,
                        http_api_deployment_diff,
                    )
                })
                .collect::<Vec<_>>()
        };

        let http_api_deployment_details = stream::iter(http_api_deployment_identities)
            .map(|details| {
                let ctx = self.ctx.clone();
                let limiter = limiter.clone();
                async move {
                    let get = async |identity: Option<&DeploymentPlanHttpApiDeploymentEntry>| {
                        match identity {
                            Some(identity) => {
                                let _permit = limiter.acquire().await?;
                                Ok::<_, anyhow::Error>(Some(
                                    ctx.api_deployment_handler()
                                        .get_http_api_deployment_revision_by_id(
                                            &identity.id,
                                            identity.revision,
                                        )
                                        .await?,
                                ))
                            }
                            None => Ok::<_, anyhow::Error>(None),
                        }
                    };

                    Ok::<_, anyhow::Error>(RollbackEntityDetails {
                        name: details.name,
                        new: get(details.new).await?,
                        current: get(details.current).await?,
                    })
                }
            })
            .buffer_unordered(parallelism)
            .try_collect::<Vec<_>>();

        let mcp_deployment_identities = if full_diff {
            rollback_diff
                .target_deployment
                .mcp_deployments
                .iter()
                .map(|deployment| deployment.domain.0.clone())
                .chain(
                    rollback_diff
                        .current_deployment
                        .mcp_deployments
                        .iter()
                        .map(|deployment| deployment.domain.0.clone()),
                )
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|domain| {
                    let domain = Domain(domain);
                    RollbackEntityDetails {
                        new: rollback_diff
                            .target_deployment
                            .mcp_deployments
                            .iter()
                            .find(|deployment| deployment.domain == domain),
                        current: rollback_diff
                            .current_deployment
                            .mcp_deployments
                            .iter()
                            .find(|deployment| deployment.domain == domain),
                        name: domain,
                    }
                })
                .collect::<Vec<_>>()
        } else {
            rollback_diff
                .diff
                .mcp_deployments
                .iter()
                .map(|(domain, mcp_deployment_diff)| {
                    RollbackEntityDetails::new_identity(
                        Domain(domain.clone()),
                        RollbackDiff::target_mcp_deployment_identity,
                        RollbackDiff::current_mcp_deployment_identity,
                        &rollback_diff,
                        mcp_deployment_diff,
                    )
                })
                .collect::<Vec<_>>()
        };

        let mcp_deployment_details = stream::iter(mcp_deployment_identities)
            .map(|details| {
                let ctx = self.ctx.clone();
                let limiter = limiter.clone();
                async move {
                    let get = async |identity: Option<
                        &golem_common::model::deployment::DeploymentPlanMcpDeploymentEntry,
                    >| {
                        match identity {
                            Some(identity) => {
                                let _permit = limiter.acquire().await?;
                                Ok::<_, anyhow::Error>(Some(
                                    ctx.api_deployment_handler()
                                        .get_mcp_deployment_revision_by_id(
                                            &identity.id,
                                            identity.revision,
                                        )
                                        .await?,
                                ))
                            }
                            None => Ok::<_, anyhow::Error>(None),
                        }
                    };

                    Ok::<_, anyhow::Error>(RollbackEntityDetails {
                        name: details.name,
                        new: get(details.new).await?,
                        current: get(details.current).await?,
                    })
                }
            })
            .buffer_unordered(parallelism)
            .try_collect::<Vec<_>>();

        let (component, http_api_deployment, mcp_deployment) = tokio::try_join!(
            component_details,
            http_api_deployment_details,
            mcp_deployment_details,
        )?;

        rollback_diff.add_details(RollbackDetails {
            component,
            http_api_deployment,
            mcp_deployment,
        })?;

        Ok(rollback_diff)
    }

    async fn apply_changes_to_stage(
        &self,
        approve_staging_steps: bool,
        allow_incompatible_changes_fallback: bool,
        deploy_diff: &DeployDiff,
    ) -> anyhow::Result<()> {
        let Some(diff_stage) = &deploy_diff.diff_stage else {
            log_skipping_up_to_date("changing staging area");
            return Ok(());
        };

        log_action("Applying", "changes to the staging area");
        let _indent = LogIndent::new();

        let component_handler = self.ctx.component_handler();
        let http_api_deployment_handler = self.ctx.api_deployment_handler();
        let interactive_handler = self.ctx.interactive_handler();

        let approve = |operation: &str, name: &str| {
            if approve_staging_steps
                && !interactive_handler.confirm_staging_next_step(operation, name)?
            {
                bail!("Aborted staging");
            }
            Ok(())
        };

        // Components that the manifest no longer has (deletions) go first.
        let staging_rank = deploy_diff
            .staging_order()?
            .into_iter()
            .enumerate()
            .map(|(index, name)| (name.0.as_str(), index + 1))
            .collect::<HashMap<_, _>>();
        let mut staged_components = diff_stage.components.iter().collect::<Vec<_>>();
        staged_components.sort_by_key(|(name, _)| staging_rank.get(name.as_str()).copied());
        for (component_name, component_diff) in staged_components {
            approve(staging_operation(component_diff), component_name)?;

            let component_name = ComponentName(component_name.to_string());

            match component_diff {
                diff::BTreeMapDiffValue::Create => {
                    component_handler
                        .create_staged_component(
                            &deploy_diff.environment,
                            &component_name,
                            deploy_diff.deployable_manifest_component(&component_name),
                        )
                        .await?
                }
                diff::BTreeMapDiffValue::Delete => {
                    component_handler
                        .delete_staged_component(
                            deploy_diff.staged_component_identity(&component_name),
                        )
                        .await?
                }
                diff::BTreeMapDiffValue::Update(component_diff) => {
                    let mut reset_fallback_applied = false;
                    let mut allow_incompatible_config = false;

                    loop {
                        match component_handler
                            .update_staged_component(
                                &deploy_diff.environment,
                                deploy_diff.staged_component_identity(&component_name),
                                deploy_diff.deployable_manifest_component(&component_name),
                                component_diff,
                                allow_incompatible_config,
                            )
                            .await
                        {
                            Ok(()) => break,
                            Err(UpdateStagedComponentError::Service(err))
                                if allow_incompatible_changes_fallback
                                    && !reset_fallback_applied
                                    && err.is_agent_config_old_config_invalid() =>
                            {
                                if !interactive_handler
                                    .confirm_reset_allow_incompatible_component_update(
                                        &component_name,
                                    )?
                                {
                                    bail!(NonSuccessfulExit);
                                }

                                log_warn_action(
                                    "Reset fallback",
                                    format!(
                                        "retrying staged update with incompatible config checks disabled for {}",
                                        component_name.0.log_color_highlight()
                                    ),
                                );
                                reset_fallback_applied = true;
                                allow_incompatible_config = true;
                                continue;
                            }
                            Err(UpdateStagedComponentError::Service(err)) => {
                                return Err(err.into());
                            }
                            Err(UpdateStagedComponentError::Other(err)) => return Err(err),
                        }
                    }
                }
            }
        }

        // A domain may hold an HTTP API deployment or an MCP deployment, not both. Deletions of
        // both kinds are staged first, so a domain can move from one kind to the other.
        for (domain, http_api_deployment_diff) in &diff_stage.http_api_deployments {
            if !matches!(http_api_deployment_diff, diff::BTreeMapDiffValue::Delete) {
                continue;
            }
            approve(staging_operation(http_api_deployment_diff), domain)?;
            http_api_deployment_handler
                .delete_staged_http_api_deployment(
                    deploy_diff.staged_http_api_deployment_identity(&Domain(domain.to_string())),
                )
                .await?;
        }

        for (domain, mcp_deployment_diff) in &diff_stage.mcp_deployments {
            if !matches!(mcp_deployment_diff, diff::BTreeMapDiffValue::Delete) {
                continue;
            }
            approve(staging_operation(mcp_deployment_diff), domain)?;
            self.ctx
                .api_deployment_handler()
                .delete_staged_mcp_deployment(
                    deploy_diff.staged_mcp_deployment_identity(&Domain(domain.to_string())),
                )
                .await?;
        }

        for (domain, http_api_deployment_diff) in &diff_stage.http_api_deployments {
            if matches!(http_api_deployment_diff, diff::BTreeMapDiffValue::Delete) {
                continue;
            }
            approve(staging_operation(http_api_deployment_diff), domain)?;

            let domain = Domain(domain.to_string());

            match http_api_deployment_diff {
                diff::BTreeMapDiffValue::Create => {
                    http_api_deployment_handler
                        .create_staged_http_api_deployment(
                            &deploy_diff.environment,
                            &domain,
                            deploy_diff.deployable_manifest_http_api_deployment(&domain),
                        )
                        .await?
                }
                diff::BTreeMapDiffValue::Delete => {}
                diff::BTreeMapDiffValue::Update(http_api_definition_diff) => {
                    http_api_deployment_handler
                        .update_staged_http_api_deployment(
                            deploy_diff.staged_http_api_deployment_identity(&domain),
                            deploy_diff.deployable_manifest_http_api_deployment(&domain),
                            http_api_definition_diff,
                        )
                        .await?
                }
            }
        }

        for (domain, mcp_deployment_diff) in &diff_stage.mcp_deployments {
            if matches!(mcp_deployment_diff, diff::BTreeMapDiffValue::Delete) {
                continue;
            }
            approve(staging_operation(mcp_deployment_diff), domain)?;

            let domain = Domain(domain.to_string());

            match mcp_deployment_diff {
                diff::BTreeMapDiffValue::Create => {
                    let mcp_deployment_handler = self.ctx.api_deployment_handler();
                    mcp_deployment_handler
                        .create_staged_mcp_deployment(
                            &deploy_diff.environment,
                            &domain,
                            deploy_diff.deployable_manifest_mcp_deployment(&domain),
                        )
                        .await?
                }
                diff::BTreeMapDiffValue::Delete => {}
                diff::BTreeMapDiffValue::Update(mcp_deployment_diff) => {
                    let mcp_deployment_handler = self.ctx.api_deployment_handler();
                    let mcp_deployment = deploy_diff.deployable_manifest_mcp_deployment(&domain);
                    let agents = mcp_deployment
                        .agents
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                golem_common::model::mcp_deployment::McpDeploymentAgentOptions {
                                    security_scheme: v
                                        .security_scheme
                                        .as_ref()
                                        .and_then(|s| s.parse().ok()),
                                },
                            )
                        })
                        .collect();
                    let tools = mcp_deployment
                        .tools
                        .iter()
                        .map(|(k, v)| {
                            Ok((
                                k.clone(),
                                golem_common::model::mcp_deployment::McpDeploymentToolOptions {
                                    owner_component: v.owner_component.clone(),
                                    security_scheme: v
                                        .security_scheme
                                        .as_ref()
                                        .map(|s| s.parse())
                                        .transpose()
                                        .map_err(anyhow::Error::msg)?,
                                    include: v.include.clone(),
                                    exclude: v.exclude.clone(),
                                },
                            ))
                        })
                        .collect::<anyhow::Result<_>>()?;

                    mcp_deployment_handler
                        .update_staged_mcp_deployment(
                            deploy_diff.staged_mcp_deployment_identity(&domain),
                            &golem_common::model::mcp_deployment::McpDeploymentUpdate {
                                current_revision: deploy_diff
                                    .staged_mcp_deployment_identity(&domain)
                                    .revision,
                                agents: Some(agents),
                                tools: Some(tools),
                            },
                            mcp_deployment_diff,
                        )
                        .await?
                }
            }
        }

        Ok(())
    }

    async fn compute_deploy_version(&self) -> anyhow::Result<DeploymentVersion> {
        let Some(source) = self.ctx.manifest_version_source().cloned() else {
            return Ok(DeploymentVersion(String::new()));
        };
        let resolved = ResolvedAppVersionSource::from_source(source);

        let app_root = {
            let app_ctx = self.ctx.app_context_lock().await;
            let app_ctx = app_ctx.some_or_err()?;
            app_ctx.application().app_root_dir().to_path_buf()
        };

        let version = compute_version(&resolved, &app_root).await?;
        Ok(DeploymentVersion(version))
    }

    /// Rejects a deployment version that the environment already has, when the environment has
    /// `versionCheck`. The server makes the same check when it deploys the staged changes, but
    /// the deployment changes the staging area before that. This check rejects the version
    /// before the staging area changes.
    async fn reject_existing_deployment_version(
        &self,
        environment: &ResolvedEnvironmentIdentity,
        deployment_version: &DeploymentVersion,
    ) -> anyhow::Result<()> {
        // The deployment applies the version check of the manifest to the environment before it
        // changes the staging area.
        let version_check = match self.ctx.manifest_environment_deployment_options() {
            Some(options) => options.version_check(),
            None => environment.server_environment.version_check,
        };
        if !version_check {
            return Ok(());
        }

        let deployments = self
            .ctx
            .golem_clients()
            .await?
            .environment
            .list_deployments(&environment.environment_id.0, Some(&deployment_version.0))
            .await
            .map_service_error()?
            .values;

        if deployments
            .iter()
            .any(|deployment| &deployment.version == deployment_version)
        {
            bail!(
                "Deployment version {} already exists in the environment {}, and the environment requires a new version for each deployment (versionCheck). Change the version to deploy these changes.",
                deployment_version.0,
                environment.environment_name.0
            );
        }

        Ok(())
    }

    async fn apply_staged_changes_to_environment(
        &self,
        deploy_diff: &DeployDiff,
        deployment_version: DeploymentVersion,
        allow_incompatible_changes_fallback: bool,
    ) -> anyhow::Result<CurrentDeployment> {
        let environment_setup = deploy_diff
            .environment_setup
            .as_ref()
            .expect("Environment setup should be prepared during deployment planning");

        let clients = self.ctx.golem_clients().await?;

        log_action("Deploying", "staged changes to the environment");

        self.upload_remote_initial_files(
            &deploy_diff.environment.environment_id,
            &deploy_diff
                .deployable_manifest
                .remote_tools
                .pending_initial_files,
        )
        .await?;
        self.upload_remote_initial_files(
            &deploy_diff.environment.environment_id,
            &deploy_diff
                .deployable_manifest
                .remote_tool_middlewares
                .pending_initial_files,
        )
        .await?;

        let mut reset_fallback_applied = false;
        let mut replace_incompatible_agent_secrets = false;
        let result = loop {
            let agent_secret_defaults = if replace_incompatible_agent_secrets {
                let mut defaults = environment_setup.agent_secret_defaults.clone();
                defaults.extend(resolve_secret_defaults(
                    environment_setup.replaceable_agent_secret_defaults.clone(),
                    &EnvVarRenderer::new(),
                )?);
                defaults
            } else {
                environment_setup.agent_secret_defaults.clone()
            };
            let deploy_result = clients
                .environment
                .deploy_environment(
                    &deploy_diff.environment.environment_id.0,
                    &DeploymentCreation {
                        current_revision: deploy_diff.current_deployment_revision(),
                        expected_deployment_hash: deploy_diff.local_deployment_hash,
                        version: deployment_version.clone(),
                        publish_tools: deploy_diff
                            .tool_publication_plan
                            .tools()
                            .iter()
                            .cloned()
                            .collect(),
                        remote_tools: deploy_diff
                            .deployable_manifest
                            .remote_tools
                            .deployments
                            .values()
                            .cloned()
                            .collect(),
                        publish_tool_middlewares: deploy_diff
                            .diffable_local_deployment
                            .published_tool_middlewares
                            .iter()
                            .map(|name| {
                                ToolMiddlewareName::try_from(name.as_str())
                                    .expect("validated middleware name")
                            })
                            .collect(),
                        remote_tool_middlewares: deploy_diff
                            .deployable_manifest
                            .remote_tool_middlewares
                            .deployments
                            .values()
                            .cloned()
                            .collect(),
                        universal_tool_middlewares: deploy_diff
                            .diffable_local_deployment
                            .universal_tool_middlewares
                            .clone(),
                        environment_tool_middleware_bindings: deploy_diff
                            .deployable_manifest
                            .environment_tool_middleware_bindings
                            .clone(),
                        agent_tool_middleware_bindings: deploy_diff
                            .deployable_manifest
                            .agent_tool_middleware_bindings
                            .clone(),
                        agent_secret_defaults,
                        quota_resource_defaults: environment_setup.resource_defaults.clone(),
                        retry_policy_defaults: environment_setup.retry_policy_defaults.clone(),
                        mcp_imports: deploy_diff.deployable_manifest.mcp_imports.clone(),
                        replace_incompatible_agent_secrets,
                    },
                )
                .await;

            match deploy_result {
                Ok(result) => break result,
                Err(err) => {
                    let service_err: ServiceError = err.into();

                    if allow_incompatible_changes_fallback
                        && !reset_fallback_applied
                        && service_err.is_agent_secret_not_compatible()
                    {
                        if !self
                            .ctx
                            .interactive_handler()
                            .confirm_reset_replace_incompatible_agent_secrets(
                                &deploy_diff.environment.environment_name,
                            )?
                        {
                            bail!(NonSuccessfulExit);
                        }

                        log_warn_action(
                            "Reset fallback",
                            "retrying deployment with incompatible secret replacement enabled",
                        );

                        reset_fallback_applied = true;
                        replace_incompatible_agent_secrets = true;
                        continue;
                    }

                    return Err(service_err.into());
                }
            }
        };

        log_action("Deployed", "all changes");

        for warning in &result.validation_warnings {
            log_warn(warning.to_string());
        }

        self.ctx.log_handler().log_output(DeploymentNewView {
            application_name: deploy_diff.environment.application_name.clone(),
            environment_name: deploy_diff.environment.environment_name.clone(),
            deployment: result.clone(),
        })?;

        Ok(result)
    }

    async fn upload_remote_initial_files(
        &self,
        environment_id: &EnvironmentId,
        files: &[PendingRemoteInitialFile],
    ) -> anyhow::Result<()> {
        if files.is_empty() {
            return Ok(());
        }

        let clients = self.ctx.golem_clients().await?;
        for file in files {
            let source = tokio::fs::File::from_std(file.content.reopen()?);
            let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(source));
            let uploaded = clients
                .environment
                .upload_environment_initial_agent_file(&environment_id.0, body)
                .await
                .map_service_error()?;
            let uploaded_hash =
                golem_common::model::agent::AgentFileContentHash(uploaded.content_hash.parse()?);
            if uploaded_hash != file.content_hash || uploaded.size != file.size {
                bail!(
                    "Environment initial file upload returned unexpected identity: expected {} ({} bytes), got {} ({} bytes)",
                    file.content_hash,
                    file.size,
                    uploaded_hash,
                    uploaded.size,
                );
            }
        }

        Ok(())
    }

    async fn rollback_environment(
        &self,
        rollback_diff: &RollbackDiff,
    ) -> anyhow::Result<CurrentDeployment> {
        let clients = self.ctx.golem_clients().await?;

        log_warn_action(
            "Rolling back",
            format!(
                "environment to revision {}",
                rollback_diff
                    .target_deployment
                    .deployment_revision
                    .get()
                    .to_string()
                    .log_color_highlight()
            ),
        );

        let result = clients
            .environment
            .rollback_environment(
                &rollback_diff.environment.environment_id.0,
                &DeploymentRollback {
                    current_revision: rollback_diff.current_deployment_meta.revision,
                    deployment_revision: rollback_diff.target_deployment.deployment_revision,
                },
            )
            .await
            .map_service_error()?;

        log_action("Rolled back", "all changes");

        for warning in &result.validation_warnings {
            log_warn(warning.to_string());
        }

        self.ctx.log_handler().log_output(DeploymentNewView {
            application_name: rollback_diff.environment.application_name.clone(),
            environment_name: rollback_diff.environment.environment_name.clone(),
            deployment: result.clone(),
        })?;

        Ok(result)
    }

    async fn apply_post_deploy_args(
        &self,
        environment_id: &EnvironmentId,
        deployment_revision: Option<DeploymentRevision>,
        post_deploy_args: &PostDeployArgs,
    ) -> PostDeployResult {
        let Some(deployment_revision) = deployment_revision else {
            return Ok(PostDeploySummary::NoDeployment);
        };

        if !post_deploy_args.is_any_set(self.ctx.deploy_args()) {
            return Ok(PostDeploySummary::NoRequestedChanges);
        }

        let env_deploy_args = self.ctx.deploy_args();

        let components = self
            .ctx
            .golem_clients()
            .await
            .map_err(PostDeployError::PrepareError)?
            .environment
            .list_deployment_components(&environment_id.0, deployment_revision.into())
            .await
            .map_service_error()
            .map_err(|err| PostDeployError::PrepareError(err.into()))?
            .values;

        if let Some(update_mode) = post_deploy_args.update_agents_mode(env_deploy_args) {
            self.ctx
                .component_handler()
                .update_agents_by_components(&components, update_mode, true, false)
                .await
                .map(|()| PostDeploySummary::AgentUpdateOk)
                .map_err(PostDeployError::AgentUpdateError)
        } else if post_deploy_args.redeploy_agents(env_deploy_args) {
            self.ctx
                .component_handler()
                .redeploy_agents_by_components(&components)
                .await
                .map(|()| PostDeploySummary::AgentRedeployOk)
                .map_err(PostDeployError::AgentRedeployError)
        } else if post_deploy_args.delete_agents(env_deploy_args) {
            self.ctx
                .component_handler()
                .delete_agents(&components)
                .await
                .map(|()| PostDeploySummary::AgentDeleteOk)
                .map_err(PostDeployError::AgentDeleteError)
        } else {
            Ok(PostDeploySummary::NoRequestedChanges)
        }
    }

    pub async fn get_server_application(
        &self,
        account_id: &AccountId,
        application_name: &ApplicationName,
    ) -> anyhow::Result<Option<golem_client::model::Application>> {
        Ok(self
            .ctx
            .golem_clients()
            .await?
            .application
            .get_account_application(&account_id.0, &application_name.0)
            .await
            .map_service_error_not_found_as_opt()?)
    }

    pub async fn get_server_application_or_err(
        &self,
        account_id: &AccountId,
        application_name: &ApplicationName,
    ) -> anyhow::Result<golem_client::model::Application> {
        match self
            .get_server_application(account_id, application_name)
            .await?
        {
            Some(application) => Ok(application),
            None => {
                log_error(format!(
                    "Application {} not found",
                    application_name.0.log_color_highlight()
                ));

                self.ctx
                    .environment_handler()
                    .show_available_application_environments()
                    .await?;

                bail!(NonSuccessfulExit)
            }
        }
    }

    pub async fn get_or_create_server_application_by_manifest(
        &self,
    ) -> anyhow::Result<Option<golem_client::model::Application>> {
        let Some(application_name) = self.ctx.manifest_environment().map(|e| &e.application_name)
        else {
            return Ok(None);
        };

        let account_id = self.ctx.account_id().await?;

        self.get_or_create_server_application(&account_id, application_name)
            .await
            .map(Some)
    }

    pub async fn get_or_create_server_application(
        &self,
        account_id: &AccountId,
        application_name: &ApplicationName,
    ) -> anyhow::Result<golem_client::model::Application> {
        match self
            .get_server_application(account_id, application_name)
            .await?
        {
            Some(application) => Ok(application),
            None => Ok(self
                .ctx
                .golem_clients()
                .await?
                .application
                .create_application(
                    &account_id.0,
                    &ApplicationCreation {
                        name: application_name.clone(),
                    },
                )
                .await
                .map_service_error()?),
        }
    }

    pub(crate) async fn prepare_packages(&self) -> anyhow::Result<()> {
        let mut app_ctx = self.ctx.app_context_lock_mut().await?;
        let app_ctx = app_ctx.some_or_err_mut()?;
        let Some(preparation) = app_ctx.package_preparation() else {
            return Ok(());
        };
        if let Some(prepared) = app_ctx.prepared_packages() {
            return prepared.validate(preparation);
        }
        let (prepared, reused) = preparation.execute(self.ctx.cancellation().token()).await?;
        log_action(
            if reused { "Up-to-date" } else { "Prepared" },
            "local file packages",
        );
        app_ctx.set_prepared_packages(prepared);
        Ok(())
    }

    pub async fn build(
        &self,
        build_config: &BuildConfig,
        component_names: Vec<ComponentName>,
        default_component_select_mode: &ApplicationComponentSelectMode,
    ) -> anyhow::Result<BuildResult> {
        let result = BuildResult {
            built: true,
            components: Vec::new(),
        };
        self.must_select_components(component_names, default_component_select_mode)
            .await?;
        let execute = build_config.should_run_step(AppBuildStep::Build)
            || build_config.should_run_step(AppBuildStep::GenBridge);
        let _operation = if execute {
            self.inspect_build_requirements(build_config).await?;
            let operation = self.ctx.start_application_operation().await?;
            self.ctx.reload_application().await?;
            operation
        } else {
            None
        };
        let Some(checked_plan) = self.prepare_build_project(build_config).await? else {
            return Ok(result);
        };
        if !build_config.should_run_step(AppBuildStep::Build)
            && !build_config.should_run_step(AppBuildStep::GenBridge)
        {
            return Ok(result);
        }
        let mut execution = crate::app::build::BuildExecution::default();
        self.execute_build_plan(build_config, &checked_plan, &mut execution)
            .await?;
        if build_config.should_run_step(AppBuildStep::Build)
            && let Some(report) = &build_config.size_report
        {
            let app_ctx = self.ctx.app_context_lock().await;
            let app_ctx = app_ctx.some_or_err()?;
            return crate::app::build::sizes::record(
                app_ctx.application(),
                &execution.completed_components(),
                matches!(report, BuildSizeReport::RawAndGzip),
            )
            .await;
        }
        Ok(result)
    }

    async fn build_with_resolved_tool_grants(
        &self,
        build_config: &BuildConfig,
        component_names: Vec<ComponentName>,
        default_component_select_mode: &ApplicationComponentSelectMode,
        resolved_tool_grants: &ResolvedToolGrants,
        resolved_tool_middleware_grants: &ResolvedToolMiddlewareGrants,
    ) -> anyhow::Result<()> {
        self.must_select_components(component_names, default_component_select_mode)
            .await?;
        let Some(checked_plan) = self.prepare_build_project(build_config).await? else {
            return Ok(());
        };
        if !build_config.should_run_step(AppBuildStep::Build)
            && !build_config.should_run_step(AppBuildStep::GenBridge)
        {
            return Ok(());
        }
        let mut execution = crate::app::build::BuildExecution::with_resolved_grants(
            resolved_tool_grants.clone(),
            resolved_tool_middleware_grants.clone(),
        );
        self.execute_build_plan(build_config, &checked_plan, &mut execution)
            .await
    }

    async fn inspect_build_requirements(&self, build_config: &BuildConfig) -> anyhow::Result<()> {
        let execution = crate::app::build::BuildExecution::default();
        let app_ctx = self.ctx.app_context_lock().await;
        crate::app::build::inspect_build_requirements(&BuildContext::new(
            app_ctx.some_or_err()?,
            build_config,
            &execution,
        ))
        .await
        .map(|_| ())
    }

    async fn prepare_build_project(
        &self,
        build_config: &BuildConfig,
    ) -> anyhow::Result<Option<crate::app::build::plan::BuildPlan>> {
        let execution = crate::app::build::BuildExecution::default();
        self.inspect_build_requirements(build_config).await?;
        let execute = build_config.should_run_step(AppBuildStep::Build)
            || build_config.should_run_step(AppBuildStep::GenBridge);
        if !execute {
            let pending_dependency_changes = if build_config.should_run_step(AppBuildStep::Check) {
                let app_ctx = self.ctx.app_context_lock().await;
                self.plan_and_apply_dependency_fixes(
                    &BuildContext::new(app_ctx.some_or_err()?, build_config, &execution),
                    false,
                )?
            } else {
                false
            };
            let pending_packages = {
                let app_ctx = self.ctx.app_context_lock().await;
                if let Some(packages) = app_ctx.some_or_err()?.package_preparation() {
                    packages.log();
                    packages.verify_outputs().is_err()
                } else {
                    false
                }
            };
            if pending_dependency_changes || pending_packages {
                logln(
                    "Project preparation is required and was not applied by check; no executable build plan was constructed. Run build and confirm the project changes before planning execution.",
                );
                return Ok(None);
            }
            let app_ctx = self.ctx.app_context_lock().await;
            return crate::app::build::preflight_build(&BuildContext::new(
                app_ctx.some_or_err()?,
                build_config,
                &execution,
            ))
            .await
            .map(Some);
        }

        if build_config.should_run_step(AppBuildStep::Check) {
            let app_ctx = self.ctx.app_context_lock().await;
            self.plan_and_apply_dependency_fixes(
                &BuildContext::new(app_ctx.some_or_err()?, build_config, &execution),
                true,
            )?;
        }
        self.ctx.reload_application().await?;
        self.prepare_packages().await?;
        let app_ctx = self.ctx.app_context_lock().await;
        crate::app::build::preflight_build(&BuildContext::new(
            app_ctx.some_or_err()?,
            build_config,
            &execution,
        ))
        .await
        .map(Some)
    }

    async fn execute_build_plan(
        &self,
        build_config: &BuildConfig,
        checked_plan: &crate::app::build::plan::BuildPlan,
        execution: &mut crate::app::build::BuildExecution,
    ) -> anyhow::Result<()> {
        use crate::app::build::BuildAdvance;
        loop {
            let advance = {
                let app_ctx = self.ctx.app_context_lock().await;
                app_ctx
                    .some_or_err()?
                    .build(build_config, checked_plan, execution)
                    .await?
            };
            match advance {
                BuildAdvance::Complete => return Ok(()),
                BuildAdvance::Prepare(inputs) => {
                    self.deliver_build_preparations(checked_plan, execution, &inputs)
                        .await?
                }
            }
        }
    }

    async fn deliver_build_preparations(
        &self,
        checked_plan: &crate::app::build::plan::BuildPlan,
        execution: &mut crate::app::build::BuildExecution,
        inputs: &BTreeSet<crate::app::build::preparation::BuildPreparationId>,
    ) -> anyhow::Result<()> {
        use crate::app::build::preparation::{BuildPreparationId, BuildPreparationOperation};
        let inventory = checked_plan.preparations();
        inventory.validate_selection(inputs, checked_plan.preparation_limits())?;
        let mut tools = BTreeSet::new();
        let mut middlewares = BTreeSet::new();
        {
            let app_ctx = self.ctx.app_context_lock().await;
            let app = app_ctx.some_or_err()?.application();
            anyhow::ensure!(
                inventory.environment.as_ref() == Some(app.environment_name()),
                "Build preparation environment changed"
            );
            for id in inputs {
                match (id, &inventory.entries[id].operation) {
                    (
                        BuildPreparationId::Tool(name),
                        BuildPreparationOperation::ToolRelease(reference),
                    ) => {
                        let actual = app
                            .remote_release_reference(name)
                            .map(|reference| reference.to_release_reference())
                            .transpose()
                            .map_err(anyhow::Error::msg)?;
                        anyhow::ensure!(
                            actual.as_ref() == Some(reference),
                            "Build preparation tool reference changed for '{name}'"
                        );
                        tools.insert(name.clone());
                    }
                    (
                        BuildPreparationId::Middleware(name),
                        BuildPreparationOperation::MiddlewareRelease(reference),
                    ) => {
                        let actual = app
                            .remote_tool_middleware_release_references()
                            .find(|(candidate, _)| *candidate == name)
                            .map(|(_, reference)| reference.to_release_reference())
                            .transpose()
                            .map_err(anyhow::Error::msg)?;
                        anyhow::ensure!(
                            actual.as_ref() == Some(reference),
                            "Build preparation middleware reference changed for '{name}'"
                        );
                        middlewares.insert(name.clone());
                    }
                    (
                        BuildPreparationId::EnvironmentTools,
                        BuildPreparationOperation::EnvironmentTools { .. },
                    ) => {}
                    _ => bail!("Invalid build preparation identity {id:?}"),
                }
            }
        }
        // Resolver output can select middleware entries. Validate that output before
        // any grant upsert, then let the fixed inventory select its consumers.
        if inputs.contains(&BuildPreparationId::EnvironmentTools) {
            let result = self
                .resolve_build_environment_tools(
                    &inventory.environment_requests().expect("checked resolver"),
                )
                .await?;
            inventory.validate_environment_result(&result, checked_plan.preparation_limits())?;
            execution.complete_environment_preparation(result);
            return Ok(());
        }
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::ManifestOnly)
            .await?;
        let tool_plan = if !tools.is_empty() {
            let mut plan = self
                .plan_tool_grant_reconciliation(&environment, None, Some(&tools))
                .await?;
            plan.retain_access_changes();
            self.validate_tool_grant_reconciliation(&environment, &plan)
                .await?;
            Some(plan)
        } else {
            None
        };
        let middleware_plan = if !middlewares.is_empty() {
            let mut plan = self
                .plan_tool_middleware_grant_reconciliation(&environment, Some(&middlewares))
                .await?;
            plan.deletions.clear();
            self.validate_tool_middleware_grant_reconciliation(&environment, &plan)
                .await?;
            Some(plan)
        } else {
            None
        };
        // Validate every selected release before applying either kind of grant.
        if let Some(mut plan) = tool_plan {
            if plan.has_changes() {
                log_action(
                    "Planning",
                    "environment tool grants required by the checked build",
                );
                self.ctx.log_handler().log_output(plan.view.clone())?;
                if !self
                    .ctx
                    .interactive_handler()
                    .confirm_tool_grant_plan_apply()?
                {
                    bail!(NonSuccessfulExit);
                }
                self.apply_tool_grant_reconciliation(&environment, &mut plan)
                    .await?;
            }
            for name in tools {
                let id = BuildPreparationId::Tool(name);
                let BuildPreparationOperation::ToolRelease(reference) =
                    &inventory.entries[&id].operation
                else {
                    unreachable!()
                };
                let grant = plan
                    .resolved_grants
                    .get(reference)
                    .context("Tool preparation returned no grant")?;
                execution.complete_tool_preparation(reference.clone(), grant.clone());
            }
        }
        if let Some(mut plan) = middleware_plan {
            if plan.has_changes() {
                if !self
                    .ctx
                    .interactive_handler()
                    .confirm_tool_grant_plan_apply()?
                {
                    bail!(NonSuccessfulExit);
                }
                self.apply_tool_middleware_grant_reconciliation(&environment, &mut plan)
                    .await?;
            }
            for name in middlewares {
                let id = BuildPreparationId::Middleware(name);
                let BuildPreparationOperation::MiddlewareRelease(reference) =
                    &inventory.entries[&id].operation
                else {
                    unreachable!()
                };
                let grant = plan
                    .resolved
                    .get(reference)
                    .context("Middleware preparation returned no grant")?;
                execution.complete_middleware_preparation(reference.clone(), grant.clone());
            }
        }
        Ok(())
    }

    async fn resolve_build_environment_tools(
        &self,
        requests: &EnvironmentToolBridgeRequests,
    ) -> anyhow::Result<ResolvedEnvironmentTools> {
        let (imports, application_tool_names) = {
            let app_ctx = self.ctx.app_context_lock().await;
            let app_ctx = app_ctx.some_or_err()?;
            let app = app_ctx.application();
            (
                app.mcp_imports(app.environment_name())
                    .cloned()
                    .unwrap_or_default(),
                app.known_application_tool_names(),
            )
        };
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::ManifestOnly)
            .await?;
        let clients = self.ctx.golem_clients().await?;
        let plan = clients
            .environment
            .get_environment_deployment_plan(&environment.environment_id.0)
            .await
            .map_service_error()?;
        let mut ambient_names = BTreeSet::new();
        for ambient in &plan.ambient_tools {
            register_ambient_tool_name(
                &ambient.name,
                ambient.definition.name(),
                &application_tool_names,
                &mut ambient_names,
            )?;
        }

        let should_resolve_mcp =
            should_resolve_mcp_imports(!imports.is_empty(), requests, &ambient_names);
        if !should_resolve_mcp {
            return Ok(ResolvedEnvironmentTools {
                environment_id: environment.environment_id,
                ambient_tools: plan.ambient_tools,
                mcp_tools: Vec::new(),
                mcp_diagnostics: Vec::new(),
            });
        }

        let imports = imports
            .into_iter()
            .enumerate()
            .map(|(index, import)| resolve_mcp_import_env_vars(import.import, index))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let import_prefixes = imports
            .iter()
            .map(|import| import.prefix.clone())
            .collect::<Vec<_>>();
        let native_names = application_tool_names
            .into_iter()
            .chain(ambient_names)
            .collect::<Vec<_>>();
        log_action(
            "Resolving",
            "MCP import metadata for generated tool clients",
        );
        let resolution = clients
            .environment
            .resolve_mcp_imports(
                &environment.environment_id.0,
                &golem_client::model::McpImportResolutionRequest {
                    imports,
                    native_tool_names: native_names,
                },
            )
            .await
            .map_service_error()?;
        let diagnostics =
            resolved_mcp_diagnostics(&import_prefixes, resolution.diagnostics, requests);
        for diagnostic in &diagnostics {
            log_warn(format!(
                "MCP import {} tool '{}': {}",
                diagnostic.import_index, diagnostic.upstream_name, diagnostic.reason
            ));
        }
        Ok(ResolvedEnvironmentTools {
            environment_id: environment.environment_id,
            ambient_tools: plan.ambient_tools,
            mcp_tools: resolution.tools,
            mcp_diagnostics: diagnostics,
        })
    }

    fn plan_and_apply_dependency_fixes(
        &self,
        build_ctx: &BuildContext<'_>,
        apply: bool,
    ) -> anyhow::Result<bool> {
        let claude_skills_ctx =
            resolve_claude_skills_context(build_ctx.application().app_root_dir())?;
        let plan = plan_dependency_fixes(build_ctx, &claude_skills_ctx)?;

        for warning in &plan.warnings {
            logln("");
            log_warn(warning);
            logln("");
        }

        if plan.is_empty() {
            if apply {
                create_claude_symlink_if_needed(
                    build_ctx.application().app_root_dir(),
                    &claude_skills_ctx,
                )?;
            }
            return Ok(false);
        }

        {
            logln("");
            log_warn_action(
                "Found",
                "missing or incompatible dependencies or configurations",
            );
            log_action(
                "Planned",
                "required changes for dependencies and configurations",
            );
            let _indent = self.ctx.log_handler().decorated_indent_primary();

            for step in &plan.steps {
                let path = step.path.display().to_string();
                logln(format!(
                    "- {} {}",
                    "update".green(),
                    path.log_color_highlight()
                ));
                let _indent = LogIndent::new();
                let _indent = self.ctx.log_handler().decorated_indent_secondary();
                log_unified_diff_for_path(
                    &step.path,
                    &diff::unified_diff(step.current.as_str(), step.new.as_str()),
                );
            }
        }

        if !apply {
            logln("Dependency and configuration changes were not applied by check.");
            return Ok(true);
        }

        if !self
            .ctx
            .interactive_handler()
            .confirm_dependency_fix_plan_apply()?
        {
            bail!(NonSuccessfulExit);
        }

        {
            logln("");
            log_action("Applying", "dependency and configuration updates");
            let _indent = LogIndent::new();

            for step in &plan.steps {
                log_action(
                    "Updating",
                    format!("{}", step.path.display().to_string().log_color_highlight()),
                );
                fs::write_str(&step.path, step.new.as_str())?;
            }
        }

        create_claude_symlink_if_needed(
            build_ctx.application().app_root_dir(),
            &claude_skills_ctx,
        )?;

        Ok(false)
    }

    pub async fn clean(
        &self,
        component_names: Vec<ComponentName>,
        default_component_select_mode: &ApplicationComponentSelectMode,
    ) -> anyhow::Result<()> {
        let _operation = self.ctx.start_application_operation().await?;
        self.ctx.initialize_for_clean().await;
        let result = async {
            self.ctx.reload_application().await?;
            let any_component_requested = !component_names.is_empty();

            self.must_select_components(component_names, default_component_select_mode)
                .await?;

            let app_ctx = self.ctx.app_context_lock().await;
            let app_ctx = app_ctx.some_or_err()?;

            let all_selected =
                app_ctx.selected_component_names().len() == app_ctx.application().component_count();

            let clean_mode = {
                if all_selected {
                    CleanMode::All
                } else if any_component_requested {
                    CleanMode::SelectedComponentsOnly
                } else {
                    match &default_component_select_mode {
                        ApplicationComponentSelectMode::CurrentDir
                        | ApplicationComponentSelectMode::Explicit(_) => {
                            CleanMode::SelectedComponentsOnly
                        }
                        ApplicationComponentSelectMode::All => CleanMode::All,
                    }
                }
            };

            app_ctx.clean(&BuildConfig::new(), clean_mode)
        }
        .await;
        self.ctx.finish_clean().await;
        result
    }

    async fn components_for_deploy_args(&self) -> anyhow::Result<Vec<ComponentDto>> {
        let clients = self.ctx.golem_clients().await?;

        let app_ctx = self.ctx.app_context_lock().await;
        let app_ctx = app_ctx.some_or_err()?;

        let selected_component_names = app_ctx
            .selected_component_names()
            .iter()
            .map(|cn| cn.as_str().parse())
            .collect::<Result<Vec<ComponentName>, _>>()
            .map_err(|err| anyhow!(err))?;

        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::ManifestOnly)
            .await?;
        let current_deployment = environment.current_deployment_or_err()?;

        let mut components = Vec::with_capacity(selected_component_names.len());
        for component_name in &selected_component_names {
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
                    bail!(NonSuccessfulExit)
                }
            }
        }
        Ok(components)
    }

    pub async fn must_select_components(
        &self,
        component_names: Vec<ComponentName>,
        default: &ApplicationComponentSelectMode,
    ) -> anyhow::Result<()> {
        self.opt_select_components(component_names, default)
            .await?
            .then_some(())
            .ok_or(anyhow!(HintError::NoApplicationManifestFound))
    }

    pub async fn opt_select_components(
        &self,
        component_names: Vec<ComponentName>,
        default: &ApplicationComponentSelectMode,
    ) -> anyhow::Result<bool> {
        self.opt_select_components_internal(component_names, default, false)
            .await
    }

    pub async fn opt_select_components_allow_not_found(
        &self,
        component_names: Vec<ComponentName>,
        default: &ApplicationComponentSelectMode,
    ) -> anyhow::Result<bool> {
        self.opt_select_components_internal(component_names, default, true)
            .await
    }

    // Returns false if there is no app
    async fn opt_select_components_internal(
        &self,
        component_names: Vec<ComponentName>,
        default: &ApplicationComponentSelectMode,
        allow_not_found: bool,
    ) -> anyhow::Result<bool> {
        let mut app_ctx = self.ctx.app_context_lock_mut().await?;
        let silent_selection = app_ctx.silent_init;
        let Some(app_ctx) = app_ctx.opt_mut()? else {
            return Ok(false);
        };

        if component_names.is_empty() {
            let _log_output = silent_selection.then(|| LogOutput::new(Output::TracingDebug));
            app_ctx.select_components(default)?
        } else {
            let fuzzy_search = FuzzySearch::new(
                app_ctx
                    .application()
                    .component_names()
                    .map(|cn| cn.as_str()),
            );

            let (found, not_found) =
                fuzzy_search.find_many(component_names.iter().map(|cn| cn.0.as_str()));

            if !not_found.is_empty() {
                if allow_not_found {
                    return Ok(false);
                }

                logln("");
                log_error(format!(
                    "The following requested component names were not found:\n{}",
                    not_found
                        .iter()
                        .map(|error| {
                            match error {
                                Error::Ambiguous {
                                    pattern,
                                    highlighted_options,
                                    ..
                                } => {
                                    format!(
                                        "  - {}, did you mean one of {}?",
                                        pattern.as_str().bold(),
                                        highlighted_options.iter().map(|cn| cn.bold()).join(", ")
                                    )
                                }
                                Error::NotFound { pattern } => {
                                    format!("  - {}", pattern.as_str().bold())
                                }
                            }
                        })
                        .join("\n")
                ));
                logln("");
                log_text_view(&AvailableComponentNamesHelp(
                    app_ctx.application().component_names().cloned().collect(),
                ));

                bail!(NonSuccessfulExit);
            }

            // Forbid distinct patterns from resolving to the same component, which would
            // otherwise select (build/deploy) that component more than once.
            let collisions = duplicate_component_matches(&found);
            if !collisions.is_empty() {
                logln("");
                log_error(format!(
                    "The following component names were matched by multiple patterns:\n{}",
                    collisions
                        .iter()
                        .map(|(option, patterns)| {
                            format!(
                                "  - {} matched by {}",
                                option.bold(),
                                patterns
                                    .iter()
                                    .map(|p| p.as_str().bold().to_string())
                                    .join(", ")
                            )
                        })
                        .join("\n")
                ));
                logln("");

                bail!(NonSuccessfulExit);
            }

            log_fuzzy_matches(&found);

            let _log_output = silent_selection.then(|| LogOutput::new(Output::TracingDebug));
            app_ctx.select_components(&ApplicationComponentSelectMode::Explicit(
                found.into_iter().map(|m| ComponentName(m.option)).collect(),
            ))?
        }
        Ok(true)
    }

    pub fn log_languages_help(&self) {
        logln(format!("\n{}", "Available languages:".underline().bold(),));
        for language in GuestLanguage::iter() {
            logln(format!(
                "- {}: {}",
                language.name(),
                language.id().log_color_highlight()
            ));
        }
    }

    pub fn log_templates_help(
        &self,
        language_filter: Option<GuestLanguage>,
        template_filter: Option<&str>,
    ) -> anyhow::Result<()> {
        if language_filter.is_none() && template_filter.is_none() {
            logln(format!(
                "\n{}",
                "Available languages and templates:".underline().bold(),
            ));
        } else {
            logln(format!("\n{}", "Matching templates:".underline().bold(),));
        }

        let templates = self
            .ctx
            .app_template_repo()?
            .search_agent_templates(language_filter, template_filter);

        for (language, templates) in templates {
            logln(format!("- {}", language.to_string().bold()));
            for (template_name, template) in templates {
                logln(format!(
                    "  - {}: {}",
                    template_name.as_str().bold(),
                    template.0.description(),
                ));
            }
        }

        Ok(())
    }

    async fn show_available_deployments(
        &self,
        environment: &ResolvedEnvironmentIdentity,
    ) -> anyhow::Result<()> {
        logln("");
        logln("Available deployments:".log_color_help_group().to_string());
        logln("");

        let deployments = self
            .ctx
            .golem_clients()
            .await?
            .environment
            .list_deployments(&environment.environment_id.0, None)
            .await
            .map_service_error()?
            .values;
        log_text_view(&DeploymentListView { deployments });

        Ok(())
    }

    async fn safe_show_available_deployments(&self, environment: &ResolvedEnvironmentIdentity) {
        if let Some(err) = self.show_available_deployments(environment).await.err() {
            log_error(format!("Failed to show available deployments: {}", err));
        }
    }
}

/// Substitutes environment variables only in the defaults of secrets that do not exist yet or
/// have no value, so defaults of secrets that already have a value do not require their
/// environment variables to be set.
fn resolve_agent_secret_defaults_without_value(
    defaults: Vec<DeploymentAgentSecretDefault>,
    secret_paths_with_value: &BTreeSet<CanonicalAgentSecretPath>,
    renderer: &EnvVarRenderer,
) -> anyhow::Result<Vec<DeploymentAgentSecretDefault>> {
    defaults
        .into_iter()
        .map(|default| {
            let path = CanonicalAgentSecretPath::from(default.path.clone());
            if secret_paths_with_value.contains(&path) {
                Ok(default)
            } else {
                resolve_secret_default(default, renderer)
            }
        })
        .collect()
}

fn resolve_secret_defaults(
    defaults: Vec<DeploymentAgentSecretDefault>,
    renderer: &EnvVarRenderer,
) -> anyhow::Result<Vec<DeploymentAgentSecretDefault>> {
    defaults
        .into_iter()
        .map(|default| resolve_secret_default(default, renderer))
        .collect()
}

fn resolve_secret_default(
    default: DeploymentAgentSecretDefault,
    renderer: &EnvVarRenderer,
) -> anyhow::Result<DeploymentAgentSecretDefault> {
    let resolved_value = renderer
        .render_json_value(&default.secret_value)
        .map_err(|err| {
            anyhow!(
                "Failed to substitute environment variable(s) in secret default value for {}: {err}",
                default.path.0.join(".").log_color_highlight()
            )
        })?;
    Ok(DeploymentAgentSecretDefault {
        path: default.path,
        secret_value: resolved_value,
    })
}

fn collect_declared_secret_value_schemas<'a>(
    declarations: impl IntoIterator<Item = (&'a SchemaGraph, &'a AgentConfigDeclarationSchema)>,
) -> anyhow::Result<BTreeMap<CanonicalAgentSecretPath, SchemaGraph>> {
    let mut schemas = BTreeMap::new();
    for (graph, config) in declarations {
        if config.source != AgentConfigSource::Secret {
            continue;
        }
        let path = CanonicalAgentSecretPath::from_segments(&config.path);
        let schema = agent_secret_value_schema(graph, &config.value_type)
            .ok_or_else(|| anyhow!("Invalid secret declaration for path '{path}'."))?;
        match schemas.entry(path) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(schema);
            }
            std::collections::btree_map::Entry::Occupied(entry) => {
                let existing: &SchemaGraph = entry.get();
                if !is_equivalent_cross_graph(existing, &existing.root, &schema, &schema.root) {
                    bail!(
                        "Conflicting secret declaration for path '{}': declared types differ.",
                        entry.key()
                    );
                }
            }
        }
    }
    Ok(schemas)
}

fn materialize_agent_secret_defaults(
    raw_default: Option<&WithSource<crate::model::app_raw::JsonObject>>,
    declared_secret_paths: &BTreeSet<Vec<String>>,
) -> (Vec<DeploymentAgentSecretDefault>, Vec<Vec<String>>) {
    let mut materialized_defaults = Vec::new();
    let mut unused_paths = Vec::new();

    if let Some(raw_default) = raw_default {
        let root = serde_json::Value::Object(raw_default.value.clone());
        let mut consumed_paths = Vec::new();

        for declared_path in declared_secret_paths {
            if let Some(secret_value) = value_at_path(&root, declared_path) {
                materialized_defaults.push(DeploymentAgentSecretDefault {
                    path: AgentSecretPath(declared_path.clone()),
                    secret_value: secret_value.clone(),
                });
                consumed_paths.push(declared_path.clone());
            }
        }

        unused_paths.extend(collect_unused_leaf_paths(&root, |leaf_path| {
            consumed_paths
                .iter()
                .any(|consumed_path| leaf_path.starts_with(consumed_path))
        }));
    }

    unused_paths.sort();
    unused_paths.dedup();

    (materialized_defaults, unused_paths)
}

/// The staging operation verb for a diff entry, used to add context to staging approval prompts.
fn staging_operation<D>(diff: &diff::BTreeMapDiffValue<D>) -> &'static str {
    match diff {
        diff::BTreeMapDiffValue::Create => "create",
        diff::BTreeMapDiffValue::Delete => "delete",
        diff::BTreeMapDiffValue::Update(_) => "update",
    }
}

/// Returns the components (sorted) that were matched by more than one fuzzy pattern,
/// each paired with the patterns that matched it. Empty when there are no collisions.
fn duplicate_component_matches(found: &[Match]) -> Vec<(String, Vec<String>)> {
    let mut duplicate_options = found
        .iter()
        .map(|m| m.option.as_str())
        .counts()
        .into_iter()
        .filter(|&(_, count)| count > 1)
        .map(|(option, _)| option.to_string())
        .collect::<Vec<_>>();
    duplicate_options.sort();

    duplicate_options
        .into_iter()
        .map(|option| {
            let patterns = found
                .iter()
                .filter(|m| m.option == option)
                .map(|m| m.pattern.clone())
                .collect::<Vec<_>>();
            (option, patterns)
        })
        .collect()
}

fn render_tool_middleware_publication_plan_entry(
    entry: &ToolMiddlewarePublicationPlanEntry,
) -> String {
    match &entry.reason {
        Some(reason) => format!(
            "{}@{}: {} ({reason})",
            entry.name, entry.version, entry.action
        ),
        None => format!("{}@{}: {}", entry.name, entry.version, entry.action),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GrantExecutionDecision, build_tool_grant_reconciliation_plan,
        canonical_mcp_diagnostic_name, default_tools_to_grant, duplicate_component_matches,
        grant_execution_decision, mcp_tools_named_like_default_tools, register_ambient_tool_name,
        render_tool_middleware_publication_plan_entry, reserved_default_tool_names,
        resolve_agent_secret_defaults_without_value, resolve_mcp_import_env_vars,
        resolve_secret_defaults, resolved_mcp_diagnostics, should_resolve_mcp_imports,
    };
    use crate::command_handler::template::EnvVarRenderer;
    use crate::fuzzy::Match;
    use crate::model::app::EnvironmentToolBridgeRequests;
    use crate::model::deploy::EnvironmentToolGrantPlanAction;
    use golem_common::model::account::{AccountEmail, AccountId, AccountSummary};
    use golem_common::model::agent_secret::{AgentSecretPath, CanonicalAgentSecretPath};
    use golem_common::model::deployment::DeploymentAgentSecretDefault;
    use golem_common::model::diff::Hash;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::environment_tool_grant::{
        EnvironmentToolGrant, EnvironmentToolGrantId, EnvironmentToolGrantLifecycle,
        EnvironmentToolGrantWithDetails,
    };
    use golem_common::model::tool::ToolName;
    use golem_common::model::tool_middleware_release::{
        ToolMiddlewarePublicationPlanAction, ToolMiddlewarePublicationPlanEntry,
    };
    use golem_common::model::tool_release::{
        ToolReleaseByCoordinates, ToolReleaseById, ToolReleaseId, ToolReleaseMetadata,
        ToolReleaseReference,
    };
    use golem_common::schema::SchemaGraph;
    use golem_common::schema::tool::{CommandNode, CommandTree, Doc, Globals, Tool};
    use jiff::Timestamp;
    use std::collections::{BTreeSet, HashMap};
    use test_r::test;

    #[test]
    fn secret_defaults_use_exact_paths_and_the_shared_plaintext_type() {
        use super::{
            AgentConfigDeclarationSchema, AgentConfigSource, WithSource,
            collect_declared_secret_value_schemas, materialize_agent_secret_defaults,
        };
        use golem_common::schema::schema_type::{SchemaType, SecretSpec};
        use serde_json::json;

        let plaintext = SchemaType::string();
        let secret = SchemaType::secret(SecretSpec {
            inner: Box::new(plaintext.clone()),
            category: None,
        });
        let optional_config = AgentConfigDeclarationSchema {
            source: AgentConfigSource::Secret,
            path: vec!["api_key".into()],
            value_type: SchemaType::option(secret.clone()),
            default_value: None,
        };
        let required_config = AgentConfigDeclarationSchema {
            value_type: secret,
            ..optional_config.clone()
        };
        let graph = SchemaGraph::empty();
        let schemas = collect_declared_secret_value_schemas([
            (&graph, &optional_config),
            (&graph, &required_config),
        ])
        .unwrap();
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas.values().next().unwrap().root, plaintext);

        let defaults = json!({"api_key": "fixture", "apiKey": "wrong spelling"});
        let (used, unused) = materialize_agent_secret_defaults(
            Some(&WithSource::new(
                Default::default(),
                defaults.as_object().unwrap().clone(),
            )),
            &schemas.into_keys().map(|path| path.0).collect(),
        );
        assert_eq!(used.len(), 1);
        assert_eq!(used[0].path, AgentSecretPath(vec!["api_key".into()]));
        assert_eq!(unused, vec![vec!["apiKey".to_string()]]);
    }

    #[test]
    fn mcp_resolution_is_skipped_when_ambient_tools_satisfy_explicit_requests() {
        let ambient_names = BTreeSet::from(["native-search".to_string()]);
        let ambient_only = EnvironmentToolBridgeRequests {
            wildcard: false,
            names: BTreeSet::from(["native-search".to_string()]),
        };
        assert!(!should_resolve_mcp_imports(
            true,
            &ambient_only,
            &ambient_names
        ));

        let mixed = EnvironmentToolBridgeRequests {
            wildcard: false,
            names: BTreeSet::from(["native-search".to_string(), "mcp-search".to_string()]),
        };
        assert!(should_resolve_mcp_imports(true, &mixed, &ambient_names));
        assert!(!should_resolve_mcp_imports(false, &mixed, &ambient_names));

        let wildcard = EnvironmentToolBridgeRequests {
            wildcard: true,
            names: BTreeSet::new(),
        };
        assert!(should_resolve_mcp_imports(true, &wildcard, &ambient_names));
    }

    #[test]
    fn ambient_tool_names_must_be_canonical_unique_and_not_declared() {
        let native = ToolName::try_from("native-search").unwrap();
        let declared = BTreeSet::from(["declared-tool".to_string()]);
        let mut ambient = BTreeSet::new();

        register_ambient_tool_name(&native, Some("native-search"), &declared, &mut ambient)
            .unwrap();
        assert_eq!(ambient, BTreeSet::from(["native-search".to_string()]));

        assert!(
            register_ambient_tool_name(&native, Some("other"), &declared, &mut BTreeSet::new())
                .unwrap_err()
                .to_string()
                .contains("mismatched definition name")
        );
        assert!(
            register_ambient_tool_name(&native, None, &declared, &mut BTreeSet::new())
                .unwrap_err()
                .to_string()
                .contains("without a name")
        );

        let declared_tool = ToolName::try_from("declared-tool").unwrap();
        assert!(
            register_ambient_tool_name(
                &declared_tool,
                Some("declared-tool"),
                &declared,
                &mut BTreeSet::new(),
            )
            .unwrap_err()
            .to_string()
            .contains("conflicts")
        );
        assert!(
            register_ambient_tool_name(&native, Some("native-search"), &declared, &mut ambient)
                .unwrap_err()
                .to_string()
                .contains("multiple ambient tools")
        );
    }

    #[test]
    fn mcp_diagnostic_names_use_rendered_prefix_and_projection_sanitization() {
        assert_eq!(
            canonical_mcp_diagnostic_name(Some("acme"), "Search Files"),
            "acme-search-files"
        );
        assert_eq!(
            canonical_mcp_diagnostic_name(None, "__Slack:Post--Message!"),
            "slack-post-message"
        );
    }

    #[test]
    fn explicit_mcp_requests_keep_only_advertised_filter_rejections() {
        let requests = EnvironmentToolBridgeRequests {
            wildcard: false,
            names: BTreeSet::from(["catalog-private-search".into()]),
        };
        let diagnostic =
            |upstream_name: &str, reason: &str| golem_client::model::McpResolvedDiagnostic {
                import_index: 0,
                upstream_name: upstream_name.into(),
                reason: reason.into(),
            };
        let diagnostics = resolved_mcp_diagnostics(
            &[Some("catalog".into())],
            vec![
                diagnostic(
                    "private_search",
                    "not selected by the import's include filter",
                ),
                diagnostic("broken", "unsupported schema"),
                diagnostic("other_filtered", "excluded by the import's exclude filter"),
            ],
            &requests,
        );

        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].canonical_name, "catalog-private-search");
        assert!(diagnostics[0].reason.contains("include filter"));
        assert_eq!(diagnostics[1].canonical_name, "catalog-broken");
        assert_eq!(diagnostics[1].reason, "unsupported schema");
    }

    #[test]
    fn mcp_import_render_error_does_not_expose_secret_template() {
        let secret_template = "{{ definitely_missing_bearer_secret }}";
        let import = golem_common::model::mcp_import::McpImportDeployment {
            url: "https://example.com/mcp".into(),
            auth: Some(golem_common::model::mcp_import::McpImportAuthInput {
                bearer: Some(secret_template.into()),
                basic: None,
            }),
            security_scheme: None,
            prefix: None,
            include: None,
            exclude: None,
            version: None,
        };

        let error = resolve_mcp_import_env_vars(import, 4)
            .unwrap_err()
            .to_string();
        assert!(error.contains("auth.bearer"));
        assert!(error.contains("definitely_missing_bearer_secret"));
        assert!(!error.contains(secret_template));
    }

    fn matched(option: &str, pattern: &str) -> Match {
        Match {
            option: option.to_string(),
            pattern: pattern.to_string(),
            exact_match: option == pattern,
        }
    }

    #[test]
    fn middleware_publication_conflict_diagnostic_includes_reason() {
        let entry = ToolMiddlewarePublicationPlanEntry {
            action: ToolMiddlewarePublicationPlanAction::Conflict,
            name: "audit".to_string(),
            version: "1.0.0".to_string(),
            reason: Some("choose a new version or disable versionCheck".to_string()),
        };

        assert_eq!(
            render_tool_middleware_publication_plan_entry(&entry),
            "audit@1.0.0: conflict (choose a new version or disable versionCheck)"
        );
    }

    #[test]
    fn detects_two_patterns_matching_the_same_component() {
        let found = vec![
            matched("payment-service", "payment-service"),
            matched("payment-service", "payment"),
        ];
        assert_eq!(
            duplicate_component_matches(&found),
            vec![(
                "payment-service".to_string(),
                vec!["payment-service".to_string(), "payment".to_string()]
            )]
        );
    }

    #[test]
    fn no_collision_for_distinct_components() {
        let found = vec![matched("a", "a"), matched("b", "b")];
        assert!(duplicate_component_matches(&found).is_empty());
    }

    #[test]
    fn tool_grant_reconciliation_is_idempotent_for_an_existing_exact_grant() {
        let current = grant("search", "1.2.0", "publisher@example.com", true, false);
        let desired = vec![ToolReleaseReference::ById(ToolReleaseById {
            release_id: current.release.id,
        })];

        let plan = build_tool_grant_reconciliation_plan(&desired, &[current]);

        assert!(plan.creations.is_empty());
        assert!(plan.deletions.is_empty());
        assert!(plan.view.entries.is_empty());
    }

    #[test]
    fn tool_grant_reconciliation_is_idempotent_for_existing_coordinates() {
        let current = grant("search", "1.2.0", "publisher@example.com", true, true);
        let desired = vec![ToolReleaseReference::ByCoordinates(
            ToolReleaseByCoordinates {
                account: AccountEmail::new("publisher@example.com"),
                name: ToolName::try_from("search").unwrap(),
                version: "1.2.0".to_string(),
            },
        )];

        let plan = build_tool_grant_reconciliation_plan(&desired, &[current]);

        assert!(plan.creations.is_empty());
        assert!(plan.deletions.is_empty());
        assert!(plan.view.entries.is_empty());
    }

    #[test]
    fn tool_grant_reconciliation_updates_id_reference_to_coordinates() {
        let current = grant("search", "1.2.0", "publisher@example.com", true, false);
        let desired = vec![ToolReleaseReference::ByCoordinates(
            ToolReleaseByCoordinates {
                account: AccountEmail::new("publisher@example.com"),
                name: ToolName::try_from("search").unwrap(),
                version: "1.2.0".to_string(),
            },
        )];

        let plan = build_tool_grant_reconciliation_plan(&desired, std::slice::from_ref(&current));

        assert!(plan.creations.is_empty());
        assert_eq!(plan.reference_updates, desired);
        assert_eq!(plan.deletions, vec![current.grant.id]);
        assert_eq!(plan.view.entries.len(), 1);
        assert_eq!(
            plan.view.entries[0].action,
            EnvironmentToolGrantPlanAction::UpdateReference
        );
        assert_eq!(plan.view.entries[0].grant_id, Some(current.grant.id));
    }

    #[test]
    fn tool_grant_reconciliation_updates_coordinate_reference_to_id() {
        let current = grant("search", "1.2.0", "publisher@example.com", true, true);
        let desired = vec![ToolReleaseReference::ById(ToolReleaseById {
            release_id: current.release.id,
        })];

        let plan = build_tool_grant_reconciliation_plan(&desired, std::slice::from_ref(&current));

        assert!(plan.creations.is_empty());
        assert_eq!(plan.reference_updates, desired);
        assert_eq!(plan.deletions, vec![current.grant.id]);
        assert_eq!(plan.view.entries.len(), 1);
        assert_eq!(
            plan.view.entries[0].action,
            EnvironmentToolGrantPlanAction::UpdateReference
        );
        assert_eq!(plan.view.entries[0].grant_id, Some(current.grant.id));
    }

    #[test]
    fn tool_grant_reconciliation_deletes_automatic_and_retains_protected_and_administrator_managed()
    {
        let automatic = grant("old-search", "1.0.0", "old@example.com", true, false);
        let mut protected = grant("host-clock", "1.0.0", "system@example.com", true, false);
        protected.grant.protected = true;
        let administrator_managed =
            grant("admin-tool", "1.0.0", "publisher@example.com", false, false);
        let desired = vec![ToolReleaseReference::ByCoordinates(
            ToolReleaseByCoordinates {
                account: AccountEmail::new("publisher@example.com"),
                name: ToolName::try_from("search").unwrap(),
                version: "1.2.0".to_string(),
            },
        )];

        let plan = build_tool_grant_reconciliation_plan(
            &desired,
            &[
                automatic.clone(),
                protected.clone(),
                administrator_managed.clone(),
            ],
        );

        assert_eq!(plan.creations, desired);
        assert_eq!(plan.deletions, vec![automatic.grant.id]);
        assert_eq!(plan.view.entries.len(), 4);
        assert!(plan.view.entries.iter().any(|entry| {
            entry.action == EnvironmentToolGrantPlanAction::RetainProtected
                && entry.grant_id == Some(protected.grant.id)
        }));
        assert!(plan.view.entries.iter().any(|entry| {
            entry.action
                == crate::model::deploy::EnvironmentToolGrantPlanAction::RetainAdministratorManaged
                && entry.grant_id == Some(administrator_managed.grant.id)
        }));
    }

    fn default_bash() -> (ToolName, ToolReleaseReference) {
        let name = ToolName::try_from("bash").unwrap();
        let reference = ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
            account: AccountEmail::new("builtin-tool-owner@golem.cloud"),
            name: name.clone(),
            version: "0.2.1".to_string(),
        });
        (name, reference)
    }

    fn default_bash_grant_pinned_by_id() -> EnvironmentToolGrantWithDetails {
        grant(
            "bash",
            "0.2.1",
            "builtin-tool-owner@golem.cloud",
            true,
            false,
        )
    }

    fn decision(
        plan: &super::ToolGrantReconciliationPlan,
        stage: bool,
        plan_only: bool,
    ) -> GrantExecutionDecision {
        grant_execution_decision(
            stage,
            plan_only,
            plan.requires_access_changes(),
            plan.has_changes(),
        )
    }

    #[test]
    fn the_grant_of_a_default_tool_is_a_part_of_the_plan() {
        let (name, reference) = default_bash();
        let plan = build_tool_grant_reconciliation_plan(std::slice::from_ref(&reference), &[]);

        assert_eq!(plan.creations, std::slice::from_ref(&reference));
        assert_eq!(plan.view.entries.len(), 1);
        assert_eq!(
            plan.view.entries[0].action,
            EnvironmentToolGrantPlanAction::Create
        );
        assert_eq!(
            default_tools_to_grant(&plan, &[(name.clone(), reference)]),
            [name]
        );
        assert_eq!(
            decision(&plan, false, false),
            GrantExecutionDecision::ConfirmApply
        );
        assert_eq!(
            decision(&plan, false, true),
            GrantExecutionDecision::StopAfterPlan
        );
        assert_eq!(
            decision(&plan, true, false),
            GrantExecutionDecision::RejectStage
        );
    }

    #[test]
    fn a_default_tool_that_is_granted_is_not_in_the_plan() {
        let (name, reference) = default_bash();
        let existing = grant(
            "bash",
            "0.2.1",
            "builtin-tool-owner@golem.cloud",
            true,
            true,
        );
        let plan = build_tool_grant_reconciliation_plan(
            std::slice::from_ref(&reference),
            std::slice::from_ref(&existing),
        );

        assert!(!plan.has_changes());
        assert!(default_tools_to_grant(&plan, &[(name, reference.clone())]).is_empty());
        assert_eq!(
            plan.resolved_grants
                .get(&reference)
                .map(|grant| grant.grant.id),
            Some(existing.grant.id)
        );
    }

    #[test]
    fn a_read_only_run_uses_a_default_tool_grant_that_is_pinned_by_id() {
        let (name, reference) = default_bash();
        let pinned = default_bash_grant_pinned_by_id();
        let mut plan = build_tool_grant_reconciliation_plan(
            std::slice::from_ref(&reference),
            std::slice::from_ref(&pinned),
        );
        assert_eq!(plan.reference_updates, std::slice::from_ref(&reference));

        plan.reuse_grants_in_other_reference_mode([&reference]);

        let used = plan
            .resolved_grants
            .get(&reference)
            .expect("the release is granted");
        assert_eq!(used.grant.id, pinned.grant.id);
        assert!(!used.grant.follow_coordinates);
        assert!(plan.deletions.is_empty());
        assert!(!plan.requires_access_changes());
        // The plan still shows the change of mode that a deployment makes.
        assert_eq!(plan.view.entries.len(), 1);
        assert_eq!(
            plan.view.entries[0].action,
            EnvironmentToolGrantPlanAction::UpdateReference
        );
        assert!(default_tools_to_grant(&plan, &[(name, reference)]).is_empty());
        for (stage, plan_only) in [(true, false), (false, true)] {
            assert_eq!(
                decision(&plan, stage, plan_only),
                GrantExecutionDecision::ContinueReadOnly
            );
        }
    }

    #[test]
    fn a_read_only_run_makes_no_grant_for_a_default_tool() {
        let (_, reference) = default_bash();
        let mut plan = build_tool_grant_reconciliation_plan(std::slice::from_ref(&reference), &[]);

        plan.reuse_grants_in_other_reference_mode([&reference]);

        assert!(plan.resolved_grants.get(&reference).is_none());
        assert_eq!(plan.creations, std::slice::from_ref(&reference));
        assert_eq!(
            decision(&plan, false, true),
            GrantExecutionDecision::StopAfterPlan
        );
        assert_eq!(
            decision(&plan, true, false),
            GrantExecutionDecision::RejectStage
        );
    }

    #[test]
    fn only_the_given_references_use_a_grant_in_the_other_reference_mode() {
        let (_, reference) = default_bash();
        let manifest_reference = ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
            account: AccountEmail::new("publisher@example.com"),
            name: ToolName::try_from("search").unwrap(),
            version: "1.2.0".to_string(),
        });
        let mut plan = build_tool_grant_reconciliation_plan(
            &[reference.clone(), manifest_reference.clone()],
            &[
                default_bash_grant_pinned_by_id(),
                grant("search", "1.2.0", "publisher@example.com", true, false),
            ],
        );
        assert_eq!(plan.reference_updates.len(), 2);

        plan.reuse_grants_in_other_reference_mode([&reference]);

        assert_eq!(plan.reference_updates, [manifest_reference]);
        assert_eq!(plan.deletions.len(), 1);
        assert!(plan.requires_access_changes());
        assert_eq!(
            decision(&plan, true, false),
            GrantExecutionDecision::RejectStage
        );
    }

    #[test]
    fn the_name_of_a_default_tool_is_reserved_when_the_deployment_has_a_tool_with_it() {
        let bash = ToolName::try_from("bash").unwrap();
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<BTreeSet<_>>()
        };
        let native = |names: &[&str]| {
            names
                .iter()
                .map(|name| ToolName::try_from(*name).unwrap())
                .collect::<BTreeSet<_>>()
        };

        // The default tool of the deployment.
        assert_eq!(
            reserved_default_tool_names([bash.clone()], &names(&["search"]), &native(&[])),
            BTreeSet::from([bash.clone()])
        );
        // A tool of the application that has the name of a default tool.
        assert_eq!(
            reserved_default_tool_names([], &names(&["bash", "search"]), &native(&[])),
            BTreeSet::from([bash.clone()])
        );
        // A native tool of the server that has the name of a default tool: the server puts it
        // into each deployment, also into one that selects no default tool.
        assert_eq!(
            reserved_default_tool_names([], &names(&["search"]), &native(&["bash", "clock"])),
            BTreeSet::from([bash])
        );
        // No tool with the name of a default tool: an import can supply one.
        assert!(
            reserved_default_tool_names([], &names(&["search"]), &native(&["clock"])).is_empty()
        );
    }

    #[test]
    fn mcp_tools_with_the_name_of_a_default_tool_are_found() {
        let default_tools = BTreeSet::from([ToolName::try_from("bash").unwrap()]);
        let imported = [(0, "catalog-lookup"), (1, "bash"), (2, "remote-bash")];

        assert_eq!(
            mcp_tools_named_like_default_tools(imported, &default_tools),
            [(1, "bash".to_string())]
        );
        assert!(mcp_tools_named_like_default_tools(imported, &BTreeSet::new()).is_empty());
    }

    fn grant(
        name: &str,
        version: &str,
        owner_email: &str,
        automatic: bool,
        follow_coordinates: bool,
    ) -> EnvironmentToolGrantWithDetails {
        let release_id = ToolReleaseId::new();
        let actor = AccountId::new();
        let now = Timestamp::now();
        let name = ToolName::try_from(name).unwrap();
        let definition = Tool {
            version: version.to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![CommandNode {
                    name: name.to_string(),
                    aliases: Vec::new(),
                    doc: Doc::default(),
                    http: None,
                    globals: Globals::default(),
                    subcommands: Vec::new(),
                    body: None,
                }],
            },
            schema: SchemaGraph::empty(),
        };
        EnvironmentToolGrantWithDetails {
            grant: EnvironmentToolGrant {
                id: EnvironmentToolGrantId::new(),
                environment_id: EnvironmentId::new(),
                tool_release_id: release_id,
                protected: false,
                automatic,
                follow_coordinates,
                lifecycle: EnvironmentToolGrantLifecycle::Active,
                created_at: now,
                created_by: actor,
                state_changed_at: now,
                state_changed_by: actor,
            },
            release: ToolReleaseMetadata {
                id: release_id,
                name,
                version: version.to_string(),
                definition,
                metadata_version: "0.1.0".to_string(),
                metadata_digest: Hash::empty(),
                source_digest: Hash::empty(),
            },
            release_owner: AccountSummary {
                id: AccountId::new(),
                name: "publisher".to_string(),
                email: AccountEmail::new(owner_email),
            },
        }
    }

    fn secret_default(path: &[&str], value: &str) -> DeploymentAgentSecretDefault {
        DeploymentAgentSecretDefault {
            path: AgentSecretPath(path.iter().map(|s| s.to_string()).collect()),
            secret_value: serde_json::json!(value),
        }
    }

    fn canonical_secret_path(path: &[&str]) -> CanonicalAgentSecretPath {
        CanonicalAgentSecretPath(path.iter().map(|s| s.to_string()).collect())
    }

    fn renderer(vars: &[(&str, &str)]) -> EnvVarRenderer {
        EnvVarRenderer::with_env_vars(
            vars.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        )
    }

    #[test]
    fn defaults_of_secrets_without_value_require_env_vars() {
        let defaults = vec![secret_default(&["db", "password"], "{{ DB_PASSWORD }}")];

        let err =
            resolve_agent_secret_defaults_without_value(defaults, &BTreeSet::new(), &renderer(&[]))
                .unwrap_err();

        assert!(err.to_string().contains("db.password"), "{err}");
    }

    #[test]
    fn only_defaults_of_secrets_without_value_are_resolved() {
        let defaults = vec![
            secret_default(&["db", "password"], "{{ DB_PASSWORD }}"),
            secret_default(&["api", "key"], "{{ API_KEY }}"),
        ];
        let with_value = BTreeSet::from([canonical_secret_path(&["db", "password"])]);

        let resolved = resolve_agent_secret_defaults_without_value(
            defaults,
            &with_value,
            &renderer(&[("API_KEY", "key-value")]),
        )
        .unwrap();

        assert_eq!(
            resolved,
            vec![
                secret_default(&["db", "password"], "{{ DB_PASSWORD }}"),
                secret_default(&["api", "key"], "key-value"),
            ]
        );
    }

    #[test]
    fn replaceable_secret_defaults_are_resolved_for_replacement() {
        let replaceable = vec![secret_default(&["db", "password"], "{{ DB_PASSWORD }}")];

        let resolved =
            resolve_secret_defaults(replaceable, &renderer(&[("DB_PASSWORD", "pwd")])).unwrap();

        assert_eq!(resolved, vec![secret_default(&["db", "password"], "pwd")]);
    }
}

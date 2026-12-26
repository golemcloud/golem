use crate::app::build::extract_component_metadata::extract_and_store_component_metadata;
use crate::app::build::task_result_marker::GenerateBridgeSdkMarkerHash;
use crate::app::context::{BuildContext, ResolvedEnvironmentTool};
use crate::bridge_gen::effect::effect_external::EffectExternalBridgeGenerator;
use crate::bridge_gen::effect::effect_guest::EffectGuestBridgeGenerator;
use crate::bridge_gen::effect::effect_tool::EffectToolBridgeGenerator;
use crate::bridge_gen::go::tool::GoToolBridgeGenerator;
use crate::bridge_gen::go::{GoBridgeGenerator, GoBridgeMode};
use crate::bridge_gen::moonbit::tool::MoonBitToolBridgeGenerator;
use crate::bridge_gen::moonbit::{MoonBitBridgeGenerator, MoonBitBridgeMode};
use crate::bridge_gen::rust::tool::RustToolBridgeGenerator;
use crate::bridge_gen::rust::{RustBridgeGenerator, RustBridgeGeneratorConfig, RustBridgeMode};
use crate::bridge_gen::scala::tool::ScalaToolBridgeGenerator;
use crate::bridge_gen::scala::{ScalaBridgeGenerator, ScalaBridgeMode};
use crate::bridge_gen::typescript::tool::TypeScriptToolBridgeGenerator;
use crate::bridge_gen::typescript::{TypeScriptBridgeGenerator, TypeScriptBridgeMode};
use crate::bridge_gen::{
    BridgeGenerator, BridgeMode, bridge_client_directory_name,
    validate_host_managed_agent_bridge_policy,
};
use crate::command::GolemCliCommand;
use crate::error::NonSuccessfulExit;
use crate::fs;
use crate::log::log_error;
use crate::log::{LogColorize, LogIndent, log_action, log_skipping_up_to_date, logln};
use crate::model::app::{
    BridgeSdkTarget, BridgeSdkTargetKind, BridgeSdkTargetSource, BridgeSdkTargetSubject,
    ComponentDependency, CustomBridgeSdkTarget,
};
use crate::model::cascade::property::tool_bindings::ToolBindingState;
use crate::model::cli_output::StructuredOutput;
use crate::model::language::GuestLanguage;
use crate::model::repl::{ReplAgentMetadata, ReplMetadata};
use crate::model::text_format::{NoTextOutput, TextOutput};
use crate::model::tool_deployment::{
    DiscoveredToolImplementation, ToolImplementationSource, resolve_local_tool_declarations,
};
use anyhow::{Context, bail};
use camino::Utf8PathBuf;
use golem_common::model::agent::ExtractedComponentMetadata;
use golem_common::model::component::ComponentName;
use golem_common::model::tool::ToolName;
use golem_common::model::tool_middleware::ToolMiddlewareInstallation;
use golem_common::model::tool_middleware::compile::synthesize_effective_definition;
use golem_common::schema::agent::AgentTypeKind;
use golem_common::schema::tool::{Tool, ToolMiddleware, ToolMiddlewareScope};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Default)]
pub(crate) struct BridgeGenerationPlan {
    pub(crate) targets: Vec<BridgeSdkTarget>,
    pub(crate) repl_metadata_by_language: BTreeMap<GuestLanguage, ReplMetadata>,
}

pub async fn gen_bridge(ctx: &BuildContext<'_>) -> anyhow::Result<()> {
    gen_bridge_with_manifest_mode_filter(ctx, None).await
}

pub async fn gen_external_bridge(ctx: &BuildContext<'_>) -> anyhow::Result<()> {
    gen_external_bridge_with_additional_collision_targets(ctx, &[]).await
}

pub async fn gen_external_bridge_with_additional_collision_targets(
    ctx: &BuildContext<'_>,
    additional_collision_targets: &[BridgeSdkTarget],
) -> anyhow::Result<()> {
    gen_bridge_with_manifest_mode_filter_and_additional_collision_targets(
        ctx,
        Some(BridgeMode::External),
        additional_collision_targets,
    )
    .await
}

async fn gen_bridge_with_manifest_mode_filter(
    ctx: &BuildContext<'_>,
    manifest_bridge_mode_filter: Option<BridgeMode>,
) -> anyhow::Result<()> {
    gen_bridge_with_manifest_mode_filter_and_additional_collision_targets(
        ctx,
        manifest_bridge_mode_filter,
        &[],
    )
    .await
}

async fn gen_bridge_with_manifest_mode_filter_and_additional_collision_targets(
    ctx: &BuildContext<'_>,
    manifest_bridge_mode_filter: Option<BridgeMode>,
    additional_collision_targets: &[BridgeSdkTarget],
) -> anyhow::Result<()> {
    let plan = plan_bridge_generation(ctx, manifest_bridge_mode_filter).await?;
    execute_bridge_generation_plan(ctx, plan, additional_collision_targets).await
}

async fn execute_bridge_generation_plan(
    ctx: &BuildContext<'_>,
    plan: BridgeGenerationPlan,
    additional_collision_targets: &[BridgeSdkTarget],
) -> anyhow::Result<()> {
    let mut collision_targets = additional_collision_targets.to_vec();
    collision_targets.extend(plan.targets.iter().cloned());
    validate_supported_bridge_targets(&collision_targets)?;
    validate_host_managed_bridge_targets(&collision_targets)?;

    if plan.targets.is_empty() {
        if !additional_collision_targets.is_empty() {
            validate_no_output_dir_collisions(additional_collision_targets)?;
        }
        write_repl_metadata(ctx, &plan).await?;
        return Ok(());
    }

    validate_no_output_dir_collisions(&collision_targets)?;

    write_repl_metadata(ctx, &plan).await?;

    log_action("Generating", "bridge SDKs");
    let _indent = LogIndent::new();

    gen_bridge_sdk_targets(ctx, plan.targets).await?;

    Ok(())
}

pub(crate) async fn plan_bridge_generation(
    ctx: &BuildContext<'_>,
    manifest_bridge_mode_filter: Option<BridgeMode>,
) -> anyhow::Result<BridgeGenerationPlan> {
    let mut plan = BridgeGenerationPlan {
        targets: match &ctx.custom_bridge_sdk_target() {
            Some(custom_target) => collect_custom_targets(ctx, custom_target).await?,
            None => collect_manifest_targets(ctx, manifest_bridge_mode_filter).await?,
        },
        ..Default::default()
    };

    if let Some(target) = ctx.repl_bridge_sdk_target() {
        let repl_targets = collect_custom_targets(ctx, target).await?;
        let repl_language = target
            .target_language
            .context("REPL bridge target requires a target language")?;
        plan.repl_metadata_by_language = repl_metadata_for_targets(repl_language, &repl_targets);

        plan.targets.extend(repl_targets);
    }

    deduplicate_bridge_targets(&mut plan.targets);

    Ok(plan)
}

fn deduplicate_bridge_targets(targets: &mut Vec<BridgeSdkTarget>) {
    let mut seen = HashSet::new();
    targets.retain(|target| {
        seen.insert((
            target.source.clone(),
            target.subject.kind(),
            target.subject.display_name().to_string(),
            target.target_language,
            target.bridge_mode,
            target.output_dir.clone(),
            serde_json::to_string(&target.rust_config)
                .expect("validated Rust config is serializable"),
        ))
    });
}

pub(crate) async fn write_repl_metadata(
    ctx: &BuildContext<'_>,
    plan: &BridgeGenerationPlan,
) -> anyhow::Result<()> {
    for (language, repl_meta) in &plan.repl_metadata_by_language {
        fs::write_str(
            ctx.application().repl_metadata_json(*language),
            &serde_json::to_string(repl_meta)?,
        )?;
        fs::write_str(
            ctx.application().repl_cli_commands_metadata_json(*language),
            &serde_json::to_string(&GolemCliCommand::collect_metadata_for_repl())?,
        )?;
    }

    Ok(())
}

pub(crate) async fn plan_explicit_manifest_guest_bridge_generation_for_components_lenient(
    ctx: &BuildContext<'_>,
    component_names: &[ComponentName],
) -> anyhow::Result<BridgeGenerationPlan> {
    Ok(BridgeGenerationPlan {
        targets: collect_manifest_targets_for_components_and_mode(
            ctx,
            component_names,
            component_names,
            Some(BridgeMode::Guest),
            true,
            true,
            false,
        )
        .await?,
        repl_metadata_by_language: BTreeMap::new(),
    })
}

#[cfg(test)]
async fn plan_dependency_guest_bridge_generation_for_components_lenient(
    ctx: &BuildContext<'_>,
    source_component_names: &[ComponentName],
    selection_scope_component_names: &[ComponentName],
) -> anyhow::Result<BridgeGenerationPlan> {
    Ok(BridgeGenerationPlan {
        targets: collect_dependency_guest_bridge_targets(
            ctx,
            source_component_names,
            selection_scope_component_names,
        )
        .await?,
        repl_metadata_by_language: BTreeMap::new(),
    })
}

pub(crate) async fn plan_manifest_external_bridge_generation_for_components_lenient(
    ctx: &BuildContext<'_>,
    component_names: &[ComponentName],
) -> anyhow::Result<BridgeGenerationPlan> {
    Ok(BridgeGenerationPlan {
        targets: collect_manifest_external_bridge_targets_for_components_lenient(
            ctx,
            component_names,
        )
        .await?,
        repl_metadata_by_language: BTreeMap::new(),
    })
}

pub(crate) async fn plan_custom_bridge_generation(
    ctx: &BuildContext<'_>,
    custom_target: &CustomBridgeSdkTarget,
) -> anyhow::Result<BridgeGenerationPlan> {
    Ok(BridgeGenerationPlan {
        targets: collect_custom_targets(ctx, custom_target).await?,
        repl_metadata_by_language: BTreeMap::new(),
    })
}

pub(crate) async fn plan_repl_bridge_generation_lenient(
    ctx: &BuildContext<'_>,
    repl_target: &CustomBridgeSdkTarget,
) -> anyhow::Result<BridgeGenerationPlan> {
    let targets = collect_custom_targets_lenient(ctx, repl_target).await?;
    let repl_language = repl_target
        .target_language
        .context("REPL bridge target requires a target language")?;
    let repl_metadata_by_language = repl_metadata_for_targets(repl_language, &targets);

    Ok(BridgeGenerationPlan {
        targets,
        repl_metadata_by_language,
    })
}

fn repl_metadata_for_targets(
    repl_language: GuestLanguage,
    targets: &[BridgeSdkTarget],
) -> BTreeMap<GuestLanguage, ReplMetadata> {
    let mut repl_metadata_by_language = BTreeMap::from([(repl_language, ReplMetadata::default())]);

    for target in targets {
        let Some(agent_type) = target.subject.as_agent() else {
            continue;
        };
        repl_metadata_by_language
            .entry(target.target_language)
            .or_default()
            .agents
            .insert(
                agent_type.type_name.clone(),
                ReplAgentMetadata {
                    client_dir: target.output_dir.clone(),
                    mode: agent_type.mode,
                },
            );
    }

    repl_metadata_by_language
}

pub(crate) async fn collect_manifest_external_bridge_targets_for_components_lenient(
    ctx: &BuildContext<'_>,
    component_names: &[ComponentName],
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    collect_manifest_targets_for_components_and_mode(
        ctx,
        component_names,
        component_names,
        Some(BridgeMode::External),
        true,
        false,
        false,
    )
    .await
}

pub(crate) async fn collect_custom_targets_lenient(
    ctx: &BuildContext<'_>,
    custom_target: &CustomBridgeSdkTarget,
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    let mut targets = vec![];

    let should_filter_by_agent_type_name = !custom_target.agent_type_names.is_empty();
    let mut agent_type_names = custom_target.agent_type_names.clone();
    for component_name in ctx.application_context().selected_component_names() {
        let component = ctx.application().component(component_name);
        if !component.wasm().exists() {
            continue;
        }

        let target_language = custom_target
            .target_language
            .or_else(|| component.guest_language())
            .unwrap_or(GuestLanguage::TypeScript);

        let mut agent_types = extract_and_store_component_metadata(ctx, component_name)
            .await?
            .agent_types;
        agent_types.retain(|agent_type| agent_type.kind == AgentTypeKind::Regular);
        if should_filter_by_agent_type_name {
            agent_types.retain(|agent_type| agent_type_names.remove(&agent_type.type_name));
        }

        for agent_type in agent_types {
            let output_dir = custom_target
                .output_dir
                .as_ref()
                .map(|output_dir| {
                    output_dir.join(bridge_client_directory_name(
                        &agent_type.type_name,
                        BridgeMode::External,
                    ))
                })
                .unwrap_or_else(|| {
                    ctx.application().bridge_sdk_dir(
                        &agent_type.type_name,
                        target_language,
                        BridgeMode::External,
                    )
                });

            targets.push(BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(component_name.clone()),
                subject: BridgeSdkTargetSubject::Agent(agent_type),
                target_language,
                bridge_mode: BridgeMode::External,
                output_dir,
                rust_config: custom_target.rust_config.clone(),
            });
        }
    }

    Ok(targets)
}

pub(crate) async fn gen_bridge_sdk_targets(
    ctx: &BuildContext<'_>,
    targets: Vec<BridgeSdkTarget>,
) -> anyhow::Result<()> {
    validate_host_managed_bridge_targets(&targets)?;

    for target in targets {
        gen_bridge_sdk_target(ctx, target).await?;
    }

    Ok(())
}

pub(crate) fn validate_host_managed_bridge_targets(
    targets: &[BridgeSdkTarget],
) -> anyhow::Result<()> {
    for target in targets {
        let BridgeSdkTargetSubject::Agent(agent) = &target.subject else {
            continue;
        };
        validate_host_managed_agent_bridge_policy(agent, target.bridge_mode)?;
    }

    Ok(())
}

async fn collect_manifest_targets(
    ctx: &BuildContext<'_>,
    bridge_mode_filter: Option<BridgeMode>,
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    let component_names = ctx
        .application_context()
        .selected_component_names()
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    collect_manifest_targets_for_components_and_mode(
        ctx,
        &component_names,
        &component_names,
        bridge_mode_filter,
        false,
        false,
        true,
    )
    .await
}

async fn collect_manifest_targets_for_components_and_mode(
    ctx: &BuildContext<'_>,
    source_component_names: &[ComponentName],
    selection_scope_component_names: &[ComponentName],
    bridge_mode_filter: Option<BridgeMode>,
    ignore_unmatched_matchers: bool,
    skip_missing_sources: bool,
    include_dependency_targets: bool,
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    let mut targets = vec![];
    let application_component_names = ctx
        .application()
        .component_names()
        .map(|component_name| component_name.as_str().to_string())
        .collect::<std::collections::BTreeSet<_>>();

    for (target_language, bridge_mode, sdk_targets) in
        ctx.application().bridge_sdks().for_all_used_modes()
    {
        if bridge_mode_filter.is_some_and(|bridge_mode_filter| bridge_mode_filter != bridge_mode) {
            continue;
        }
        let rust_config = sdk_targets
            .generator_config
            .rust()
            .cloned()
            .unwrap_or_default();

        collect_agent_manifest_targets_for_entry(
            ctx,
            source_component_names,
            selection_scope_component_names,
            bridge_mode,
            target_language,
            sdk_targets.agents.clone().into_set(),
            &application_component_names,
            ignore_unmatched_matchers,
            skip_missing_sources,
            &rust_config,
            &mut targets,
        )
        .await?;

        collect_tool_manifest_targets_for_entry(
            ctx,
            source_component_names,
            selection_scope_component_names,
            bridge_mode,
            target_language,
            sdk_targets
                .tools
                .as_ref()
                .map(|tools| tools.clone().into_set())
                .unwrap_or_default(),
            &application_component_names,
            ignore_unmatched_matchers,
            skip_missing_sources,
            &mut targets,
        )
        .await?;
    }

    for target in targets
        .iter()
        .filter(|target| target.bridge_mode == BridgeMode::Guest)
    {
        if let BridgeSdkTargetSubject::Tool { rpc_name, .. } = &target.subject {
            let metadata = ctx.extracted_metadata();
            let bindings = ctx.application().environment_tool_bindings()?;
            for provider in
                local_tool_middleware_components(ctx, bindings.get(rpc_name.as_str()), &metadata)?
            {
                if ctx.application().component(&provider).wasm().exists() {
                    extract_and_store_component_metadata(ctx, &provider).await?;
                }
            }
            let metadata = ctx.extracted_metadata();
            let missing =
                local_tool_middleware_components(ctx, bindings.get(rpc_name.as_str()), &metadata)?
                    .into_iter()
                    .filter(|provider| !metadata.contains_key(provider))
                    .collect::<Vec<_>>();
            if !missing.is_empty() {
                bail!(
                    "Cannot generate guest client for '{rpc_name}': middleware metadata is unavailable; discovery still requires components {}. Build their artifacts before gen-bridge.",
                    missing.iter().map(ComponentName::as_str).join(", ")
                );
            }
        }
    }
    let metadata = ctx.extracted_metadata();
    let raw_guest_targets = targets
        .iter()
        .filter(|target| target.bridge_mode == BridgeMode::Guest)
        .count();
    let mut external = targets
        .iter()
        .filter(|target| target.bridge_mode != BridgeMode::Guest)
        .cloned()
        .collect::<Vec<_>>();
    external.extend(present_guest_tool_targets(
        ctx,
        targets
            .into_iter()
            .filter(|target| target.bridge_mode == BridgeMode::Guest)
            .collect(),
        &metadata,
    )?);
    if external
        .iter()
        .filter(|target| target.bridge_mode == BridgeMode::Guest)
        .count()
        != raw_guest_targets
    {
        bail!(
            "Cannot generate the requested guest tool client: local middleware metadata is unavailable. Build its provider before running the gen-bridge step."
        );
    }
    let mut targets = external;
    if include_dependency_targets
        && bridge_mode_filter.is_none_or(|bridge_mode| bridge_mode == BridgeMode::Guest)
    {
        targets.extend(
            collect_dependency_guest_bridge_targets(
                ctx,
                source_component_names,
                selection_scope_component_names,
            )
            .await?,
        );
    }

    Ok(targets)
}

#[allow(clippy::too_many_arguments)]
async fn collect_agent_manifest_targets_for_entry(
    ctx: &BuildContext<'_>,
    source_component_names: &[ComponentName],
    selection_scope_component_names: &[ComponentName],
    bridge_mode: BridgeMode,
    target_language: GuestLanguage,
    mut matchers: BTreeSet<String>,
    application_component_names: &BTreeSet<String>,
    ignore_unmatched_matchers: bool,
    skip_missing_sources: bool,
    rust_config: &RustBridgeGeneratorConfig,
    targets: &mut Vec<BridgeSdkTarget>,
) -> anyhow::Result<()> {
    if matchers.is_empty() {
        return Ok(());
    }

    let is_matching_all = matchers.remove("*");
    // An agent type matcher reads the metadata of every source component, also after a match,
    // so that the metadata index rejects an agent type that two components define.
    let has_agent_type_matchers = matchers
        .iter()
        .any(|matcher| !application_component_names.contains(matcher.as_str()));

    for component_name in source_component_names {
        if skip_missing_sources && !ctx.application().component(component_name).wasm().exists() {
            continue;
        }

        let is_matching_component = matchers.remove(component_name.as_str());

        if !is_matching_all && !is_matching_component && !has_agent_type_matchers {
            continue;
        }

        let mut agent_types = extract_and_store_component_metadata(ctx, component_name)
            .await?
            .agent_types;

        agent_types.retain(|agent_type| agent_type.kind == AgentTypeKind::Regular);
        if !is_matching_all && !is_matching_component {
            agent_types.retain(|agent_type| matchers.contains(agent_type.type_name.as_str()));
        }

        for agent_type in agent_types {
            matchers.remove(agent_type.type_name.as_str());

            let output_dir = ctx.application().bridge_sdk_dir(
                &agent_type.type_name,
                target_language,
                bridge_mode,
            );
            targets.push(BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(component_name.clone()),
                subject: BridgeSdkTargetSubject::Agent(agent_type),
                target_language,
                bridge_mode,
                output_dir,
                rust_config: rust_config.clone(),
            });
        }
    }

    if !ignore_unmatched_matchers && !matchers.is_empty() {
        for component_name in ctx.application().component_names() {
            if !selection_scope_component_names.contains(component_name) {
                matchers.remove(component_name.as_str());
            }
        }
    }

    if !ignore_unmatched_matchers && !matchers.is_empty() {
        logln("");
        log_error(format!(
            "The following agent matchers were not found during {} bridge SDK generation: {}",
            bridge_sdk_target_name(target_language, bridge_mode).log_color_highlight(),
            matchers
                .iter()
                .map(|at| at.as_str().log_color_highlight().to_string())
                .join(", ")
        ));
        bail!(NonSuccessfulExit)
    }

    Ok(())
}

fn collect_remote_tool_manifest_targets_for_entry(
    ctx: &BuildContext<'_>,
    bridge_mode: BridgeMode,
    target_language: GuestLanguage,
    matchers: &mut BTreeSet<String>,
    is_matching_all: bool,
    targets: &mut Vec<BridgeSdkTarget>,
) -> anyhow::Result<()> {
    for (name, _) in ctx.application().remote_release_references() {
        if !is_matching_all && !matchers.remove(name.as_str()) {
            continue;
        }
        let grant = ctx
            .release_grant_by_name(name)
            .with_context(|| format!("Remote tool '{name}' has no resolved bridge dependency"))?;
        targets.push(BridgeSdkTarget {
            source: BridgeSdkTargetSource::RemoteRelease {
                release_id: grant.release.id,
                version: grant.release.version.clone(),
                metadata_version: grant.release.metadata_version.clone(),
                metadata_digest: grant.release.metadata_digest,
                source_digest: grant.release.source_digest,
                manifest_source: ctx.application().tool_declarations()[name].source.clone(),
            },
            subject: BridgeSdkTargetSubject::Tool {
                definition: grant.release.definition.clone(),
                rpc_name: name.to_string(),
            },
            target_language,
            bridge_mode,
            output_dir: ctx
                .application()
                .tool_bridge_sdk_dir(name.as_str(), target_language),
            rust_config: Default::default(),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn collect_tool_manifest_targets_for_entry(
    ctx: &BuildContext<'_>,
    source_component_names: &[ComponentName],
    selection_scope_component_names: &[ComponentName],
    bridge_mode: BridgeMode,
    target_language: GuestLanguage,
    mut matchers: BTreeSet<String>,
    application_component_names: &BTreeSet<String>,
    ignore_unmatched_matchers: bool,
    skip_missing_sources: bool,
    targets: &mut Vec<BridgeSdkTarget>,
) -> anyhow::Result<()> {
    if matchers.is_empty() {
        return Ok(());
    }

    if let Some(error) = BridgeSdkTargetKind::Tool.support_error(bridge_mode, target_language) {
        logln("");
        log_error(error);
        bail!(NonSuccessfulExit)
    }

    let is_matching_all = matchers.remove("*");
    collect_remote_tool_manifest_targets_for_entry(
        ctx,
        bridge_mode,
        target_language,
        &mut matchers,
        is_matching_all,
        targets,
    )?;

    for component_name in source_component_names {
        if skip_missing_sources && !ctx.application().component(component_name).wasm().exists() {
            continue;
        }

        let is_matching_component = matchers.remove(component_name.as_str());

        if !is_matching_all
            && !is_matching_component
            && matchers
                .iter()
                .all(|matcher| application_component_names.contains(matcher.as_str()))
        {
            continue;
        }

        let tools = extract_and_store_component_metadata(ctx, component_name)
            .await?
            .tools;
        validate_no_ambient_tool_collisions(ctx, component_name, &tools)?;

        collect_local_tool_manifest_targets_for_component(
            ctx.application(),
            component_name,
            bridge_mode,
            target_language,
            &mut matchers,
            is_matching_all,
            is_matching_component,
            &tools,
            ctx.application_context()
                .installed_component(component_name)
                .is_some(),
            targets,
        )?;
    }

    let environment_tool_names = ctx
        .ambient_tools()
        .iter()
        .map(|tool| tool.name.to_string())
        .chain(
            ctx.mcp_tools()
                .iter()
                .map(|tool| {
                    tool.definition
                        .name()
                        .context("MCP tool has no name")
                        .map(ToString::to_string)
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        )
        .collect::<BTreeSet<_>>();
    for name in environment_tool_names {
        if ctx
            .application()
            .tool_declarations()
            .keys()
            .any(|declared| declared.as_str() == name.as_str())
        {
            continue;
        }
        let is_matching_name = matchers.remove(&name);
        if !is_matching_all && !is_matching_name {
            continue;
        }
        let tool_name = ToolName::try_from(name.as_str()).map_err(anyhow::Error::msg)?;
        targets.push(environment_tool_bridge_target(
            ctx,
            &tool_name,
            target_language,
            bridge_mode,
            ctx.application()
                .tool_bridge_sdk_dir(&name, target_language),
        )?);
    }

    if !ignore_unmatched_matchers && !matchers.is_empty() {
        for component_name in ctx.application().component_names() {
            if !selection_scope_component_names.contains(component_name) {
                matchers.remove(component_name.as_str());
            }
        }
    }

    if !ignore_unmatched_matchers && !matchers.is_empty() {
        for matcher in &matchers {
            let Ok(name) = ToolName::try_from(matcher.as_str()) else {
                continue;
            };
            if ctx.environment_tool_diagnostic(&name).is_some() {
                ctx.environment_tool(&name)?;
            }
        }
        logln("");
        log_error(format!(
            "The following tool matchers were not found during {} bridge SDK generation: {}",
            bridge_sdk_target_name(target_language, bridge_mode).log_color_highlight(),
            matchers
                .iter()
                .map(|at| at.as_str().log_color_highlight().to_string())
                .join(", ")
        ));
        bail!(NonSuccessfulExit)
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_local_tool_manifest_targets_for_component(
    application: &crate::model::app::Application,
    component_name: &ComponentName,
    bridge_mode: BridgeMode,
    target_language: GuestLanguage,
    matchers: &mut BTreeSet<String>,
    is_matching_all: bool,
    is_matching_component: bool,
    tools: &[Tool],
    is_package: bool,
    targets: &mut Vec<BridgeSdkTarget>,
) -> anyhow::Result<()> {
    for (name, tool) in component_tool_declarations(application, component_name, tools, is_package)
    {
        if !is_matching_all && !is_matching_component && !matchers.contains(name.as_str()) {
            continue;
        }
        matchers.remove(name.as_str());

        let output_dir = application.tool_bridge_sdk_dir(name.as_str(), target_language);
        targets.push(BridgeSdkTarget {
            source: BridgeSdkTargetSource::local(component_name.clone()),
            subject: BridgeSdkTargetSubject::Tool {
                rpc_name: name.to_string(),
                definition: tool,
            },
            target_language,
            bridge_mode,
            output_dir,
            rust_config: Default::default(),
        });
    }

    Ok(())
}

pub(super) fn component_tool_declarations(
    application: &crate::model::app::Application,
    component_name: &ComponentName,
    tools: &[Tool],
    is_package: bool,
) -> BTreeMap<ToolName, Tool> {
    let implementations = tools
        .iter()
        .filter_map(|tool| {
            let name = ToolName::try_from(tool.name()?).ok()?;
            Some((
                name,
                vec![DiscoveredToolImplementation {
                    definition: tool.clone(),
                    implementation: ToolImplementationSource::Component {
                        component_name: component_name.clone(),
                    },
                    diagnostic_source: Some(
                        application.component(component_name).source().to_path_buf(),
                    ),
                }],
            ))
        })
        .collect();
    let package_components = if is_package {
        BTreeSet::from([component_name.clone()])
    } else {
        BTreeSet::new()
    };
    resolve_local_tool_declarations(
        &mut application.tool_declarations().clone(),
        implementations,
        &package_components,
    )
    .into_iter()
    .map(|(name, mut sources)| (name, sources.remove(0).definition))
    .collect()
}

async fn collect_dependency_guest_bridge_targets(
    ctx: &BuildContext<'_>,
    source_component_names: &[ComponentName],
    selection_scope_component_names: &[ComponentName],
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    let mut extracted = BTreeMap::new();

    for component_name in source_component_names {
        if ctx.application().component(component_name).wasm().exists() {
            extracted.insert(
                component_name.clone(),
                extract_and_store_component_metadata(ctx, component_name).await?,
            );
        }
    }
    let available_sources = extracted.keys().cloned().collect::<Vec<_>>();
    extracted.extend(ctx.extracted_metadata());
    resolve_dependency_guest_bridge_inputs(
        ctx,
        &available_sources,
        selection_scope_component_names,
        &extracted,
    )
}

pub(super) fn resolve_dependency_guest_bridge_inputs(
    ctx: &BuildContext<'_>,
    source_component_names: &[ComponentName],
    selection_scope_component_names: &[ComponentName],
    extracted: &BTreeMap<ComponentName, ExtractedComponentMetadata>,
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    let mut targets = Vec::new();
    for component_name in source_component_names {
        let Some(metadata) = extracted.get(component_name) else {
            continue;
        };
        validate_no_ambient_tool_collisions(ctx, component_name, &metadata.tools)?;
        collect_dependency_agent_bridge_targets(
            ctx,
            component_name,
            &metadata.agent_types,
            selection_scope_component_names,
            &mut targets,
        );

        for (tool_name, tool) in component_tool_declarations(
            ctx.application(),
            component_name,
            &metadata.tools,
            ctx.application_context()
                .installed_component(component_name)
                .is_some(),
        ) {
            let dependency = ComponentDependency::Tool {
                source: crate::model::app::SubjectSource::Local {
                    component_name: component_name.clone(),
                },
                tool_name: tool_name.clone(),
            };
            let target_languages = dependency_guest_bridge_target_languages(
                ctx,
                &dependency,
                selection_scope_component_names,
            );

            for target_language in target_languages {
                let output_dir = ctx
                    .application()
                    .dependency_tool_bridge_sdk_dir(tool_name.as_str(), target_language);
                targets.push(BridgeSdkTarget {
                    source: BridgeSdkTargetSource::local(component_name.clone()),
                    subject: BridgeSdkTargetSubject::Tool {
                        definition: tool.clone(),
                        rpc_name: tool_name.to_string(),
                    },
                    target_language,
                    bridge_mode: BridgeMode::Guest,
                    output_dir,
                    rust_config: Default::default(),
                });
            }
        }
    }

    let remote_tool_dependencies = selection_scope_component_names
        .iter()
        .flat_map(|component_name| {
            ctx.application()
                .component(component_name)
                .properties()
                .dependencies
                .clone()
                .into_iter()
        })
        .filter(|dependency| {
            matches!(
                dependency,
                ComponentDependency::Tool {
                    source: crate::model::app::SubjectSource::RemoteRelease,
                    ..
                }
            )
        })
        .collect::<BTreeSet<_>>();

    for dependency in remote_tool_dependencies {
        let ComponentDependency::Tool {
            source: crate::model::app::SubjectSource::RemoteRelease,
            tool_name,
        } = &dependency
        else {
            unreachable!()
        };
        let grant = ctx.release_grant_by_name(tool_name).with_context(|| {
            format!("Remote tool '{tool_name}' has no resolved bridge dependency")
        })?;
        for target_language in dependency_guest_bridge_target_languages(
            ctx,
            &dependency,
            selection_scope_component_names,
        ) {
            targets.push(BridgeSdkTarget {
                source: BridgeSdkTargetSource::RemoteRelease {
                    release_id: grant.release.id,
                    version: grant.release.version.clone(),
                    metadata_version: grant.release.metadata_version.clone(),
                    metadata_digest: grant.release.metadata_digest,
                    source_digest: grant.release.source_digest,
                    manifest_source: ctx.application().tool_declarations()[tool_name]
                        .source
                        .clone(),
                },
                subject: BridgeSdkTargetSubject::Tool {
                    definition: grant.release.definition.clone(),
                    rpc_name: tool_name.to_string(),
                },
                target_language,
                bridge_mode: BridgeMode::Guest,
                output_dir: ctx
                    .application()
                    .dependency_tool_bridge_sdk_dir(tool_name.as_str(), target_language),
                rust_config: Default::default(),
            });
        }
    }

    let imported_dependencies = selection_scope_component_names
        .iter()
        .flat_map(|name| {
            ctx.application()
                .component(name)
                .properties()
                .dependencies
                .clone()
        })
        .filter(|dependency| {
            matches!(
                dependency,
                ComponentDependency::Tool {
                    source: crate::model::app::SubjectSource::EnvironmentTool,
                    ..
                }
            )
        })
        .collect::<BTreeSet<_>>();
    for dependency in imported_dependencies {
        let ComponentDependency::Tool { tool_name, .. } = &dependency else {
            unreachable!()
        };
        for target_language in dependency_guest_bridge_target_languages(
            ctx,
            &dependency,
            selection_scope_component_names,
        ) {
            targets.push(environment_tool_bridge_target(
                ctx,
                tool_name,
                target_language,
                BridgeMode::Guest,
                ctx.application()
                    .dependency_tool_bridge_sdk_dir(tool_name.as_str(), target_language),
            )?);
        }
    }

    present_guest_tool_targets(ctx, targets, extracted)
}

fn present_guest_tool_targets(
    ctx: &BuildContext<'_>,
    targets: Vec<BridgeSdkTarget>,
    extracted: &BTreeMap<ComponentName, ExtractedComponentMetadata>,
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    let environment_bindings = ctx.application().environment_tool_bindings()?;
    let mut ready_targets = Vec::new();
    for mut target in targets {
        let BridgeSdkTargetSubject::Tool {
            definition,
            rpc_name,
        } = &mut target.subject
        else {
            ready_targets.push(target);
            continue;
        };
        let environment = environment_bindings.get(rpc_name.as_str());
        let Some(middleware_definitions) =
            resolve_binding_middleware_definitions(ctx, extracted, environment, false)?
        else {
            continue;
        };
        *definition = apply_presented_tool_definitions(definition, &middleware_definitions)?;
        ready_targets.push(target);
    }

    Ok(ready_targets)
}

fn resolve_binding_middleware_definitions(
    ctx: &BuildContext<'_>,
    extracted: &BTreeMap<ComponentName, ExtractedComponentMetadata>,
    binding: Option<&ToolBindingState>,
    require_complete_discovery: bool,
) -> anyhow::Result<Option<Vec<ToolMiddleware>>> {
    let installations = binding
        .map(ToolBindingState::middleware_installations)
        .transpose()
        .map_err(anyhow::Error::msg)?
        .flatten()
        .unwrap_or_default();
    let mut definitions = Vec::new();
    for installation in installations {
        let declaration = ctx
            .application()
            .tool_middleware_declarations()
            .get(&installation.name)
            .with_context(|| format!("Tool middleware '{}' is not declared", installation.name))?;
        if declaration.value.release.is_some() {
            let definition = ctx.remote_middleware_definition(&installation.name)?;
            find_middleware_definition(&installation, std::slice::from_ref(&definition))?;
            definitions.push(definition);
            continue;
        }
        let candidates = if let Some(component) = &declaration.value.component {
            vec![component.clone()]
        } else {
            ctx.application().component_names().cloned().collect()
        };
        if require_complete_discovery {
            let missing = candidates
                .iter()
                .filter(|name| !extracted.contains_key(*name))
                .map(ComponentName::as_str)
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                bail!(
                    "Tool middleware '{}' metadata is unavailable; discovery still requires components {}. Build their artifacts before gen-bridge.",
                    installation.name,
                    missing.join(", ")
                );
            }
        }
        let mut matches = Vec::new();
        for name in &candidates {
            if let Some(metadata) = extracted.get(name) {
                for definition in &metadata.tool_middlewares {
                    if definition.name == installation.name.as_str()
                        || definition
                            .aliases
                            .iter()
                            .any(|alias| alias == installation.name.as_str())
                    {
                        matches.push((name, definition));
                    }
                }
            }
        }
        match matches.as_slice() {
            [] if candidates.iter().any(|name| !extracted.contains_key(name)) => return Ok(None),
            [] => bail!(
                "Tool middleware '{}' was not discovered in its declared provider scope",
                installation.name
            ),
            [(_, definition)] => {
                // A compiled presentation can unlock consumers; successful builds still require
                // complete discovery, which rejects any subsequently discovered duplicate.
                find_middleware_definition(&installation, std::slice::from_ref(*definition))?;
                definitions.push((*definition).clone());
            }
            _ => bail!(
                "Tool middleware '{}' has ambiguous providers: {}",
                installation.name,
                matches.iter().map(|(name, _)| name.as_str()).join(", ")
            ),
        }
    }
    Ok(Some(definitions))
}

pub(crate) fn local_tool_middleware_components(
    ctx: &BuildContext<'_>,
    binding: Option<&ToolBindingState>,
    extracted: &BTreeMap<ComponentName, ExtractedComponentMetadata>,
) -> anyhow::Result<BTreeSet<ComponentName>> {
    let installations = binding
        .map(ToolBindingState::middleware_installations)
        .transpose()
        .map_err(anyhow::Error::msg)?
        .flatten()
        .unwrap_or_default();
    let mut components = BTreeSet::new();
    for installation in installations {
        let declaration = ctx
            .application()
            .tool_middleware_declarations()
            .get(&installation.name)
            .with_context(|| format!("Tool middleware '{}' is not declared", installation.name))?;
        if declaration.value.release.is_some() {
            continue;
        }
        if let Some(component) = &declaration.value.component {
            components.insert(component.clone());
        } else {
            let providers = extracted
                .iter()
                .filter(|(_, metadata)| {
                    metadata.tool_middlewares.iter().any(|middleware| {
                        middleware.name == installation.name.as_str()
                            || middleware
                                .aliases
                                .iter()
                                .any(|alias| alias == installation.name.as_str())
                    })
                })
                .map(|(component, _)| component.clone())
                .collect::<BTreeSet<_>>();
            if ctx
                .application()
                .component_names()
                .any(|name| !extracted.contains_key(name))
            {
                components.extend(
                    ctx.application()
                        .component_names()
                        .filter(|name| !extracted.contains_key(*name))
                        .cloned(),
                );
            } else if providers.is_empty() {
                bail!("Tool middleware '{}' was not discovered", installation.name);
            } else {
                if providers.len() > 1 {
                    bail!(
                        "Tool middleware '{}' has ambiguous providers",
                        installation.name
                    );
                }
            }
        }
    }
    Ok(components)
}

pub(crate) fn validate_dependency_tool_bridge_presentations(
    ctx: &BuildContext<'_>,
    extracted: &BTreeMap<ComponentName, ExtractedComponentMetadata>,
    targets: &[BridgeSdkTarget],
) -> anyhow::Result<()> {
    if !targets
        .iter()
        .any(|target| matches!(target.subject, BridgeSdkTargetSubject::Tool { .. }))
    {
        return Ok(());
    }
    let environment_bindings = ctx.application().environment_tool_bindings()?;
    for target in targets {
        let BridgeSdkTargetSubject::Tool {
            definition,
            rpc_name,
        } = &target.subject
        else {
            continue;
        };
        let tool_name = ToolName::try_from(rpc_name.as_str()).map_err(anyhow::Error::msg)?;
        let selected_name = ctx
            .application()
            .tool_declarations()
            .get(&tool_name)
            .and_then(|declaration| declaration.value.tool.as_ref())
            .unwrap_or(&tool_name);
        let tool = match &target.source {
            BridgeSdkTargetSource::Local { component_name } => extracted
                .get(component_name)
                .and_then(|metadata| {
                    metadata
                        .tools
                        .iter()
                        .find(|tool| tool.name() == Some(selected_name.as_str()))
                })
                .with_context(|| {
                    format!("Tool '{rpc_name}' was not discovered in component '{component_name}'")
                })?
                .clone(),
            BridgeSdkTargetSource::RemoteRelease { .. } => ctx
                .release_grant_by_name(&tool_name)
                .with_context(|| {
                    format!("Remote tool '{tool_name}' has no resolved bridge dependency")
                })?
                .release
                .definition
                .clone(),
            BridgeSdkTargetSource::AmbientNative { .. }
            | BridgeSdkTargetSource::McpImport { .. } => match ctx.environment_tool(&tool_name)? {
                ResolvedEnvironmentTool::Ambient(tool) => tool.definition.clone(),
                ResolvedEnvironmentTool::Mcp(tool) => tool.definition.clone(),
            },
        };
        let middleware_definitions = resolve_binding_middleware_definitions(
            ctx,
            extracted,
            environment_bindings.get(rpc_name.as_str()),
            true,
        )?
        .with_context(|| format!("Tool middleware metadata for '{rpc_name}' is unavailable"))?;
        let effective = apply_presented_tool_definitions(&tool, &middleware_definitions)?;
        if &effective != definition {
            bail!(
                "Tool '{rpc_name}' has a declaration middleware-presented definition that differs from the generated {} bridge.",
                target.target_language
            );
        }
    }
    Ok(())
}

fn apply_presented_tool_definitions(
    tool: &Tool,
    middleware_definitions: &[ToolMiddleware],
) -> anyhow::Result<Tool> {
    let mut effective = tool.clone();
    for definition in middleware_definitions.iter().rev() {
        if let ToolMiddlewareScope::Monomorphic(scope) = &definition.scope {
            effective = synthesize_effective_definition(
                &scope.presented,
                scope.expected.as_ref(),
                &effective,
            )
            .map_err(anyhow::Error::msg)?;
        }
    }
    Ok(effective)
}

fn find_middleware_definition<'a>(
    installation: &ToolMiddlewareInstallation,
    definitions: &'a [ToolMiddleware],
) -> anyhow::Result<&'a ToolMiddleware> {
    let definition = definitions
        .iter()
        .find(|definition| {
            definition.name == installation.name.as_str()
                || definition
                    .aliases
                    .iter()
                    .any(|alias| alias == installation.name.as_str())
        })
        .with_context(|| format!("Tool middleware '{}' was not discovered", installation.name))?;
    if installation
        .version
        .as_ref()
        .is_some_and(|version| version != &definition.version)
    {
        bail!(
            "Tool middleware '{}' requested version does not match definition version {}",
            installation.name,
            definition.version
        );
    }
    Ok(definition)
}

fn collect_dependency_agent_bridge_targets(
    ctx: &BuildContext<'_>,
    component_name: &ComponentName,
    agent_types: &[golem_common::schema::AgentTypeSchema],
    selection_scope_component_names: &[ComponentName],
    targets: &mut Vec<BridgeSdkTarget>,
) {
    for agent_type in agent_types {
        if agent_type.kind != AgentTypeKind::Regular {
            continue;
        }
        let dependency = ComponentDependency::Agent {
            component_name: component_name.clone(),
            agent_type_name: agent_type.type_name.clone(),
        };
        let target_languages = dependency_guest_bridge_target_languages(
            ctx,
            &dependency,
            selection_scope_component_names,
        );

        for target_language in target_languages {
            let output_dir = ctx
                .application()
                .dependency_bridge_sdk_dir(&agent_type.type_name, target_language);
            targets.push(BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(component_name.clone()),
                subject: BridgeSdkTargetSubject::Agent(agent_type.clone()),
                target_language,
                bridge_mode: BridgeMode::Guest,
                output_dir,
                rust_config: dependency_agent_rust_config(
                    ctx,
                    target_language,
                    component_name,
                    agent_type.type_name.as_str(),
                ),
            });
        }
    }
}

fn dependency_agent_rust_config(
    ctx: &BuildContext<'_>,
    target_language: GuestLanguage,
    component_name: &ComponentName,
    agent_type_name: &str,
) -> RustBridgeGeneratorConfig {
    if target_language != GuestLanguage::Rust {
        return Default::default();
    }
    let Some(targets) = ctx
        .application()
        .bridge_sdks()
        .get(GuestLanguage::Rust, BridgeMode::Guest)
    else {
        return Default::default();
    };
    let matchers = targets.agents.clone().into_set();
    if matchers.contains("*")
        || matchers.contains(component_name.as_str())
        || matchers.contains(agent_type_name)
    {
        targets.generator_config.rust().cloned().unwrap_or_default()
    } else {
        Default::default()
    }
}

pub(crate) fn validate_no_ambient_tool_collisions(
    ctx: &BuildContext<'_>,
    component_name: &ComponentName,
    tools: &[golem_common::schema::tool::Tool],
) -> anyhow::Result<()> {
    let ambient_names = ctx
        .ambient_tools()
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<BTreeSet<_>>();
    for tool in tools {
        if let Some(name) = tool.name()
            && ambient_names.contains(name)
        {
            bail!(
                "Tool '{name}' is provided both by ambient native metadata and component '{component_name}'"
            );
        }
    }
    Ok(())
}

fn environment_tool_bridge_target(
    ctx: &BuildContext<'_>,
    tool_name: &ToolName,
    target_language: GuestLanguage,
    bridge_mode: BridgeMode,
    output_dir: std::path::PathBuf,
) -> anyhow::Result<BridgeSdkTarget> {
    let (source, definition) = match ctx.environment_tool(tool_name)? {
        ResolvedEnvironmentTool::Ambient(tool) => (
            BridgeSdkTargetSource::AmbientNative {
                environment_id: ctx
                    .environment_tools_id()
                    .context("Ambient tool metadata has no selected environment identity")?,
                release_id: tool.release_id,
                version: tool.version.0.clone(),
                metadata_version: tool.metadata_version.0.clone(),
                metadata_digest: tool.metadata_digest,
                source_digest: tool.source_digest,
                manifest_source: ctx
                    .application()
                    .selected_environment_source()
                    .context("Selected environment has no declaring manifest")?
                    .to_path_buf(),
            },
            tool.definition.clone(),
        ),
        ResolvedEnvironmentTool::Mcp(tool) => (
            BridgeSdkTargetSource::McpImport {
                import_index: tool.import_index,
                projection_digest: tool.digest.clone(),
                manifest_source: ctx
                    .application()
                    .mcp_imports_source(ctx.application().environment_name())
                    .context("MCP imports have no declaring manifest")?
                    .to_path_buf(),
            },
            tool.definition.clone(),
        ),
    };
    Ok(BridgeSdkTarget {
        source,
        subject: BridgeSdkTargetSubject::Tool {
            definition,
            rpc_name: tool_name.to_string(),
        },
        target_language,
        bridge_mode,
        output_dir,
        rust_config: Default::default(),
    })
}

fn dependency_guest_bridge_target_languages(
    ctx: &BuildContext<'_>,
    dependency: &ComponentDependency,
    selection_scope_component_names: &[ComponentName],
) -> BTreeSet<GuestLanguage> {
    selection_scope_component_names
        .iter()
        .filter(|consumer_component_name| {
            ctx.application()
                .component(consumer_component_name)
                .properties()
                .dependencies
                .contains(dependency)
        })
        .filter_map(|consumer_component_name| {
            ctx.application()
                .component(consumer_component_name)
                .guest_language()
        })
        .filter(|language| supported_dependency_guest_bridge_target_language(dependency, *language))
        .collect()
}

fn supported_dependency_guest_bridge_target_language(
    dependency: &ComponentDependency,
    language: GuestLanguage,
) -> bool {
    match dependency {
        ComponentDependency::Agent { .. } => {
            BridgeSdkTargetKind::Agent.supports(BridgeMode::Guest, language)
        }
        ComponentDependency::Tool { .. } => {
            BridgeSdkTargetKind::Tool.supports(BridgeMode::Guest, language)
        }
    }
}

async fn collect_custom_targets(
    ctx: &BuildContext<'_>,
    custom_target: &CustomBridgeSdkTarget,
) -> anyhow::Result<Vec<BridgeSdkTarget>> {
    let mut targets = vec![];

    let should_filter_by_agent_type_name = !custom_target.agent_type_names.is_empty();
    let mut agent_type_names = custom_target.agent_type_names.clone();
    for component_name in ctx.application_context().selected_component_names() {
        let component = ctx.application().component(component_name);
        let target_language = custom_target
            .target_language
            .or_else(|| component.guest_language())
            .unwrap_or(GuestLanguage::TypeScript);

        let agent_types = {
            let mut agent_types = extract_and_store_component_metadata(ctx, component_name)
                .await?
                .agent_types;

            agent_types.retain(|agent_type| agent_type.kind == AgentTypeKind::Regular);
            if should_filter_by_agent_type_name {
                agent_types.retain(|agent_type| agent_type_names.remove(&agent_type.type_name));
            }

            agent_types
        };

        for agent_type in agent_types {
            let output_dir = custom_target
                .output_dir
                .as_ref()
                .map(|output_dir| {
                    output_dir.join(bridge_client_directory_name(
                        &agent_type.type_name,
                        BridgeMode::External,
                    ))
                })
                .unwrap_or_else(|| {
                    ctx.application().bridge_sdk_dir(
                        &agent_type.type_name,
                        target_language,
                        BridgeMode::External,
                    )
                });

            targets.push(BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(component_name.clone()),
                subject: BridgeSdkTargetSubject::Agent(agent_type),
                target_language,
                bridge_mode: BridgeMode::External,
                output_dir,
                rust_config: custom_target.rust_config.clone(),
            });
        }
    }

    if !agent_type_names.is_empty() {
        logln("");
        log_error(format!(
            "The following agent type names were not found: {}",
            agent_type_names
                .iter()
                .map(|at| at.as_str().log_color_highlight().to_string())
                .join(", ")
        ));
        bail!(NonSuccessfulExit)
    }

    Ok(targets)
}

async fn gen_bridge_sdk_target(
    ctx: &BuildContext<'_>,
    target: BridgeSdkTarget,
) -> anyhow::Result<()> {
    let freshness_source = match &target.source {
        BridgeSdkTargetSource::Local { component_name } => {
            ctx.application().component(component_name).wasm()
        }
        BridgeSdkTargetSource::RemoteRelease {
            manifest_source, ..
        }
        | BridgeSdkTargetSource::McpImport {
            manifest_source, ..
        }
        | BridgeSdkTargetSource::AmbientNative {
            manifest_source, ..
        } => manifest_source.clone(),
    };
    let target_name = target.subject.display_name().to_string();
    let target_kind = target.subject.kind().as_str();
    let output_dir = Utf8PathBuf::try_from(target.output_dir)?;

    ctx.new_task_up_to_date_check()
        .with_task_result_marker(GenerateBridgeSdkMarkerHash {
            output_dir: output_dir.as_std_path(),
            source: &target.source,
            tool_definition: match &target.subject {
                BridgeSdkTargetSubject::Tool { definition, .. } => Some(definition),
                BridgeSdkTargetSubject::Agent(_) => None,
            },
            target_name: &target_name,
            kind: target_kind,
            language: &target.target_language,
            bridge_mode: target.bridge_mode,
            rust_config: target.rust_config.clone(),
        })?
        .with_sources(|| vec![&freshness_source])
        .with_targets(|| vec![&output_dir])
        .run_async_or_skip(
            || async {
                log_action(
                    "Generating",
                    format!(
                        "{} bridge SDK for {} to {}",
                        bridge_sdk_target_name(target.target_language, target.bridge_mode)
                            .log_color_highlight(),
                        target_name.as_str().log_color_highlight(),
                        output_dir.log_color_highlight(),
                    ),
                );
                let _indent = LogIndent::new();

                match target.subject {
                    BridgeSdkTargetSubject::Agent(agent_type) => {
                        let mut generator: Box<dyn BridgeGenerator> = match (target.target_language, target.bridge_mode) {
                        (GuestLanguage::Rust, BridgeMode::External) => {
                            Box::new(RustBridgeGenerator::new_with_mode_and_config(
                                agent_type,
                                &output_dir,
                                false,
                                RustBridgeMode::ExternalRest,
                                target.rust_config.clone(),
                            )?)
                        }
                        (GuestLanguage::Rust, BridgeMode::Guest) => {
                            Box::new(RustBridgeGenerator::new_with_mode_and_config(
                                agent_type,
                                &output_dir,
                                false,
                                RustBridgeMode::GuestWasmRpc,
                                target.rust_config.clone(),
                            )?)
                        }
                        (GuestLanguage::TypeScript, BridgeMode::External) => Box::new(
                            TypeScriptBridgeGenerator::new(agent_type, &output_dir, false)?,
                        ),
                        (GuestLanguage::TypeScript, BridgeMode::Guest) => {
                            Box::new(TypeScriptBridgeGenerator::new_with_mode(
                                agent_type,
                                &output_dir,
                                false,
                                TypeScriptBridgeMode::GuestWasmRpc,
                            )?)
                        }
                        (GuestLanguage::Effect, BridgeMode::External) => Box::new(
                            EffectExternalBridgeGenerator::new(agent_type, &output_dir, false)?,
                        ),
                        (GuestLanguage::Effect, BridgeMode::Guest) => {
                            Box::new(EffectGuestBridgeGenerator::new(
                                agent_type,
                                &output_dir,
                                false,
                            )?)
                        }
                        (GuestLanguage::Scala, BridgeMode::External) => {
                            Box::new(ScalaBridgeGenerator::new_with_mode(
                                agent_type,
                                &output_dir,
                                false,
                                ScalaBridgeMode::ExternalRest,
                            )?)
                        }
                        (GuestLanguage::Scala, BridgeMode::Guest) => {
                            Box::new(ScalaBridgeGenerator::new_with_mode(
                                agent_type,
                                &output_dir,
                                false,
                                ScalaBridgeMode::GuestWasmRpc,
                            )?)
                        }
                        (GuestLanguage::MoonBit, BridgeMode::External) => {
                            Box::new(MoonBitBridgeGenerator::new(agent_type, &output_dir, false)?)
                        }
                        (GuestLanguage::MoonBit, BridgeMode::Guest) => {
                            Box::new(MoonBitBridgeGenerator::new_with_mode(
                                agent_type,
                                &output_dir,
                                false,
                                MoonBitBridgeMode::GuestWasmRpc,
                            )?)
                        }
                        (GuestLanguage::Go, BridgeMode::Guest) => {
                            Box::new(GoBridgeGenerator::new_with_mode(
                                agent_type,
                                &output_dir,
                                GoBridgeMode::GuestWasmRpc,
                            )?)
                        }
                        (GuestLanguage::Go, BridgeMode::External) => {
                            Box::new(GoBridgeGenerator::new_with_mode(
                                agent_type,
                                &output_dir,
                                GoBridgeMode::ExternalRest,
                            )?)
                        }
                    };

                        fs::remove(&output_dir)?;
                        generator.generate()
                    }
                    BridgeSdkTargetSubject::Tool {
                        definition: tool,
                        rpc_name,
                    } => match (target.target_language, target.bridge_mode) {
                        (GuestLanguage::Rust, BridgeMode::Guest) => {
                            fs::remove(&output_dir)?;
                            RustToolBridgeGenerator::new_with_rpc_tool_name(
                                tool,
                                rpc_name,
                                &output_dir,
                                false,
                            )?.generate()
                        }
                        (GuestLanguage::Scala, BridgeMode::Guest) => {
                            fs::remove(&output_dir)?;
                            ScalaToolBridgeGenerator::new_with_rpc_tool_name(tool, rpc_name, &output_dir, false)?.generate()
                        }
                        (GuestLanguage::TypeScript, BridgeMode::Guest) => {
                            fs::remove(&output_dir)?;
                            TypeScriptToolBridgeGenerator::new_with_rpc_tool_name(tool, rpc_name, &output_dir, false)?.generate()
                        }
                        (GuestLanguage::Effect, BridgeMode::Guest) => {
                            fs::remove(&output_dir)?;
                            EffectToolBridgeGenerator::new_with_rpc_tool_name(tool, rpc_name, &output_dir, false)?.generate()
                        }
                        (GuestLanguage::MoonBit, BridgeMode::Guest) => {
                            fs::remove(&output_dir)?;
                            MoonBitToolBridgeGenerator::new_with_rpc_tool_name(tool, rpc_name, &output_dir, false)?.generate()
                        }
                        (GuestLanguage::Go, BridgeMode::Guest) => {
                            fs::remove(&output_dir)?;
                            GoToolBridgeGenerator::new_with_rpc_tool_name(tool, rpc_name, &output_dir, false)?.generate()
                        }
                        _ => bail!("tool guest bridge generation is only implemented for Rust, TypeScript, Effect, Scala, MoonBit and Go guest bridges"),
                    },
                }
            },
            || {
                log_skipping_up_to_date(format!(
                    "generating {} bridge SDK for {} to {}",
                    bridge_sdk_target_name(target.target_language, target.bridge_mode)
                        .log_color_highlight(),
                    target_name.as_str().log_color_highlight(),
                    output_dir.log_color_highlight()
                ));
            },
        )
        .await
}

fn bridge_sdk_target_name(language: GuestLanguage, bridge_mode: BridgeMode) -> String {
    match bridge_mode {
        BridgeMode::External => language.to_string(),
        BridgeMode::Guest => format!("{} internal", language),
    }
}

pub(crate) fn validate_no_output_dir_collisions(targets: &[BridgeSdkTarget]) -> anyhow::Result<()> {
    let mut resolved_targets = Vec::new();

    for target in targets {
        let output_dir = fs::absolute_lexical_path(&target.output_dir)?;
        resolved_targets.push((output_dir, target));
    }

    let mut collisions = Vec::new();
    for (index, (left_output_dir, left_target)) in resolved_targets.iter().enumerate() {
        for (right_output_dir, right_target) in resolved_targets.iter().skip(index + 1) {
            if left_output_dir == right_output_dir
                || left_output_dir.starts_with(right_output_dir)
                || right_output_dir.starts_with(left_output_dir)
            {
                collisions.push((left_output_dir, left_target, right_output_dir, right_target));
            }
        }
    }

    if !collisions.is_empty() {
        for (left_output_dir, left_target, right_output_dir, right_target) in collisions {
            logln("");
            log_error(format!(
                "Bridge SDK target output directories overlap: {} for {} resolves to {}, {} for {} resolves to {}",
                bridge_sdk_target_name(left_target.target_language, left_target.bridge_mode),
                left_target.subject.display_name(),
                left_output_dir.log_color_highlight(),
                bridge_sdk_target_name(right_target.target_language, right_target.bridge_mode),
                right_target.subject.display_name(),
                right_output_dir.log_color_highlight(),
            ));
        }
        bail!(NonSuccessfulExit)
    }

    Ok(())
}

pub(crate) fn validate_supported_bridge_targets(targets: &[BridgeSdkTarget]) -> anyhow::Result<()> {
    for target in targets {
        if target.target_language != GuestLanguage::Rust && target.rust_config.is_configured() {
            bail!("Rust bridge generator configuration requires a Rust target language");
        }
        let target_kind = target.subject.kind();
        if let Some(error) = target_kind.support_error(target.bridge_mode, target.target_language) {
            bail!(error);
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateBridgeResult {
    pub generated: bool,
}

impl NoTextOutput for GenerateBridgeResult {}
impl TextOutput for GenerateBridgeResult {}

impl StructuredOutput for GenerateBridgeResult {
    const KIND: &'static str = "generate-bridge";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::app::{Application, ApplicationPreload, ComponentPresetSelector};
    use crate::model::app_raw;
    use golem_common::model::agent::{AgentConfigSource, AgentMode, AgentTypeName, Snapshotting};
    use golem_common::model::component::ComponentName;
    use golem_common::schema::agent::AgentConfigDeclarationSchema;
    use golem_common::schema::tool::{
        CommandNode, CommandTree, Doc, Globals, MonomorphicToolMiddlewareScope, Tool,
    };
    use golem_common::schema::{
        AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, NamedField,
        OutputSchema, SchemaGraph, SchemaType,
    };
    use golem_schema::Empty;
    use indoc::indoc;
    use strum::IntoEnumIterator;
    use tempfile::{TempDir, tempdir};
    use test_r::test;

    #[test]
    fn configured_internal_target_is_applied_to_the_consumed_dependency_bridge() {
        for custom_output in [false, true] {
            let output_dir = if custom_output {
                "      outputDir: generated/internal\n"
            } else {
                ""
            };
            let (application, _dir) = application_from_manifest(&format!(
                r#"
app: configured-internal
environments:
  local:
    server: local
componentTemplates:
  rust-component:
    guestLanguage: rust
    componentWasm: consumer.wasm
components:
  app:provider:
    componentWasm: provider.wasm
  app:consumer:
    templates: rust-component
    dependencies:
      agents: [app:provider/ShoppingCart]
bridge:
  rust:
    internal:
      agents: [ShoppingCart]
{output_dir}      additionalDerives: [".*=Eq"]
"#,
            ));
            let app_ctx = crate::app::context::ApplicationContext::for_test(application);
            let build_config = crate::model::app::BuildConfig::default();
            let execution = crate::app::build::BuildExecution::default();
            let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
            let provider = ComponentName("app:provider".into());
            let consumer = ComponentName("app:consumer".into());
            let shopping_cart = agent_type("ShoppingCart");
            let mut targets = Vec::new();

            collect_dependency_agent_bridge_targets(
                &ctx,
                &provider,
                std::slice::from_ref(&shopping_cart),
                std::slice::from_ref(&consumer),
                &mut targets,
            );

            assert_eq!(targets.len(), 1);
            let dependency_target = &targets[0];
            assert_eq!(dependency_target.target_language, GuestLanguage::Rust);
            assert_eq!(
                dependency_target.output_dir,
                ctx.application()
                    .dependency_bridge_sdk_dir(&shopping_cart.type_name, GuestLanguage::Rust,)
            );
            assert!(
                serde_json::to_string(&dependency_target.rust_config)
                    .unwrap()
                    .contains("Eq")
            );

            let manifest_targets = ctx
                .application()
                .bridge_sdks()
                .get(GuestLanguage::Rust, BridgeMode::Guest)
                .unwrap();
            let explicit_target = BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(provider.clone()),
                subject: BridgeSdkTargetSubject::Agent(shopping_cart.clone()),
                target_language: GuestLanguage::Rust,
                bridge_mode: BridgeMode::Guest,
                output_dir: ctx.application().bridge_sdk_dir(
                    &shopping_cart.type_name,
                    GuestLanguage::Rust,
                    BridgeMode::Guest,
                ),
                rust_config: manifest_targets.generator_config.rust().unwrap().clone(),
            };
            let mut combined = vec![dependency_target.clone(), explicit_target];
            deduplicate_bridge_targets(&mut combined);
            assert_eq!(combined.len(), if custom_output { 2 } else { 1 });
        }
    }

    #[test]
    fn otherwise_identical_targets_with_different_rust_configs_conflict() {
        let dir = tempdir().unwrap();
        let target = bridge_sdk_target(
            "ConflictAgent",
            GuestLanguage::Rust,
            dir.path().join("bridge"),
        );
        let mut configured = target.clone();
        configured.rust_config = RustBridgeGeneratorConfig::from_cli(
            &[".*=Eq".into()],
            &[],
            std::path::Path::new("/work"),
        )
        .unwrap();
        let mut targets = vec![target, configured];

        deduplicate_bridge_targets(&mut targets);

        assert_eq!(targets.len(), 2);
        assert!(validate_no_output_dir_collisions(&targets).is_err());
    }

    #[test]
    async fn mcp_manifest_targets_cover_all_languages_and_preserve_native_precedence() {
        let (application, _dir) = application_from_manifest(
            r#"
app: imported-tools
environments:
  local:
    server: local
mcp:
  imports:
    local:
      - url: https://tools.example/mcp
components:
  app:second:
    componentWasm: provider.wasm
tools:
  echo:
    component: app:second
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let tools = ["echo", "search"].map(|name| golem_client::model::McpResolvedTool {
            import_index: 2,
            upstream_name: name.into(),
            digest: format!("{name}-digest"),
            definition: tool(name),
        });
        let environment_tools = crate::app::context::ResolvedEnvironmentTools {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            ambient_tools: vec![ambient_tool("clock")],
            mcp_tools: tools.into(),
            mcp_diagnostics: Vec::new(),
        };
        let execution = crate::app::build::BuildExecution::default()
            .with_environment_tools(environment_tools.clone());
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
        let mut targets = vec![BridgeSdkTarget {
            source: BridgeSdkTargetSource::local(ComponentName("app:second".into())),
            subject: BridgeSdkTargetSubject::Tool {
                definition: tool("echo"),
                rpc_name: "echo".to_string(),
            },
            target_language: GuestLanguage::Rust,
            bridge_mode: BridgeMode::Guest,
            output_dir: ctx
                .application()
                .tool_bridge_sdk_dir("echo", GuestLanguage::Rust),
            rust_config: Default::default(),
        }];
        for language in GuestLanguage::iter() {
            collect_tool_manifest_targets_for_entry(
                &ctx,
                &[],
                &[],
                BridgeMode::Guest,
                language,
                BTreeSet::from(["*".into()]),
                &BTreeSet::new(),
                false,
                true,
                &mut targets,
            )
            .await
            .unwrap();
        }
        // The local tool once, then an ambient and an imported tool per language.
        assert_eq!(targets.len(), 1 + 2 * GuestLanguage::iter().count());
        assert!(matches!(
            targets[0].source,
            BridgeSdkTargetSource::Local { .. }
        ));
        for language in GuestLanguage::iter() {
            let names = targets
                .iter()
                .filter(|target| target.target_language == language)
                .map(|target| target.subject.display_name())
                .collect::<BTreeSet<_>>();
            let expected = if language == GuestLanguage::Rust {
                BTreeSet::from(["clock", "echo", "search"])
            } else {
                BTreeSet::from(["clock", "search"])
            };
            assert_eq!(names, expected);
        }
        assert_eq!(
            targets
                .iter()
                .filter(|target| matches!(
                    target.source,
                    BridgeSdkTargetSource::AmbientNative { .. }
                ))
                .count(),
            GuestLanguage::iter().count()
        );
        assert!(
            targets
                .iter()
                .filter(|target| target.subject.display_name() == "search")
                .all(|target| matches!(&target.source,
            BridgeSdkTargetSource::McpImport { import_index: 2, projection_digest, manifest_source }
                if projection_digest.ends_with("-digest") && manifest_source.is_file()))
        );
        let mut named = vec![];
        collect_tool_manifest_targets_for_entry(
            &ctx,
            &[],
            &[],
            BridgeMode::Guest,
            GuestLanguage::Rust,
            BTreeSet::from(["search".into()]),
            &BTreeSet::new(),
            false,
            true,
            &mut named,
        )
        .await
        .unwrap();
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].subject.display_name(), "search");
        assert!(
            collect_tool_manifest_targets_for_entry(
                &ctx,
                &[],
                &[],
                BridgeMode::Guest,
                GuestLanguage::Rust,
                BTreeSet::from(["absent".into()]),
                &BTreeSet::new(),
                false,
                true,
                &mut vec![]
            )
            .await
            .is_err()
        );
    }

    #[test]
    async fn wildcard_does_not_duplicate_an_mcp_tool_shadowed_by_an_ambient_tool() {
        let (application, _dir) = application_from_manifest(
            r#"
app: environment-tools
environments:
  local:
    server: local
mcp:
  imports:
    local:
      - url: https://tools.example/mcp
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let environment_tools = crate::app::context::ResolvedEnvironmentTools {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            ambient_tools: vec![ambient_tool("search")],
            mcp_tools: vec![golem_client::model::McpResolvedTool {
                import_index: 1,
                upstream_name: "upstream-search".into(),
                digest: "projection-identity".into(),
                definition: tool("search"),
            }],
            mcp_diagnostics: Vec::new(),
        };
        let execution = crate::app::build::BuildExecution::default()
            .with_environment_tools(environment_tools.clone());
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
        let mut targets = Vec::new();

        collect_tool_manifest_targets_for_entry(
            &ctx,
            &[],
            &[],
            BridgeMode::Guest,
            GuestLanguage::Rust,
            BTreeSet::from(["*".into()]),
            &BTreeSet::new(),
            false,
            true,
            &mut targets,
        )
        .await
        .unwrap();

        assert_eq!(targets.len(), 1);
        assert!(matches!(
            targets[0].source,
            BridgeSdkTargetSource::AmbientNative { .. }
        ));
    }

    #[test]
    async fn explicit_environment_tool_request_reports_mcp_projection_diagnostic() {
        let (application, _dir) = application_from_manifest(
            r#"
app: rejected-import
environments:
  local:
    server: local
mcp:
  imports:
    local:
      - url: https://tools.example/mcp
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let environment_tools = crate::app::context::ResolvedEnvironmentTools {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            ambient_tools: Vec::new(),
            mcp_tools: Vec::new(),
            mcp_diagnostics: vec![crate::app::context::ResolvedMcpDiagnostic {
                canonical_name: "acme-search-files".into(),
                import_index: 2,
                upstream_name: "Search Files".into(),
                reason: "unsupported schema".into(),
            }],
        };
        let execution = crate::app::build::BuildExecution::default()
            .with_environment_tools(environment_tools.clone());
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);

        let error = collect_tool_manifest_targets_for_entry(
            &ctx,
            &[],
            &[],
            BridgeMode::Guest,
            GuestLanguage::Rust,
            BTreeSet::from(["acme-search-files".into()]),
            &BTreeSet::new(),
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("acme-search-files"));
        assert!(error.contains("MCP import 2"));
        assert!(error.contains("Search Files"));
        assert!(error.contains("unsupported schema"));
    }

    #[test]
    fn discovered_local_and_ambient_tool_names_are_a_collision() {
        let (application, _dir) = application_from_manifest(
            r#"
app: duplicate-tool
environments:
  local:
    server: local
components:
  app:provider:
    componentWasm: provider.wasm
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let environment_tools = crate::app::context::ResolvedEnvironmentTools {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            ambient_tools: vec![ambient_tool("search")],
            mcp_tools: Vec::new(),
            mcp_diagnostics: Vec::new(),
        };
        let execution = crate::app::build::BuildExecution::default()
            .with_environment_tools(environment_tools.clone());
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);

        let error = validate_no_ambient_tool_collisions(
            &ctx,
            &ComponentName("app:provider".into()),
            &[tool("search")],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("both by ambient native metadata and component 'app:provider'"));
    }

    #[test]
    fn ambient_middleware_and_provision_do_not_change_bridge_target_input() {
        let (application, _dir) = application_from_manifest(
            r#"
app: middleware-transparent
environments:
  local:
    server: local
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let environment_id = golem_common::model::environment::EnvironmentId::new();
        let original = ambient_tool("search");
        let mut configured = original.clone();
        configured
            .provision
            .env
            .insert("TOOL_MODE".into(), "configured".into());
        configured.environment_binding.version = Some("deployment-only".into());
        configured.environment_binding.middleware = Some(Vec::new());

        let original_tools = crate::app::context::ResolvedEnvironmentTools {
            environment_id,
            ambient_tools: vec![original],
            mcp_tools: Vec::new(),
            mcp_diagnostics: Vec::new(),
        };
        let configured_tools = crate::app::context::ResolvedEnvironmentTools {
            environment_id,
            ambient_tools: vec![configured],
            mcp_tools: Vec::new(),
            mcp_diagnostics: Vec::new(),
        };
        let original_execution = crate::app::build::BuildExecution::default()
            .with_environment_tools(original_tools.clone());
        let original_ctx = BuildContext::new(&app_ctx, &build_config, &original_execution);
        let configured_execution = crate::app::build::BuildExecution::default()
            .with_environment_tools(configured_tools.clone());
        let configured_ctx = BuildContext::new(&app_ctx, &build_config, &configured_execution);
        let name = ToolName::try_from("search").unwrap();
        let output_dir = app_ctx
            .application()
            .tool_bridge_sdk_dir("search", GuestLanguage::Rust);

        let original_target = environment_tool_bridge_target(
            &original_ctx,
            &name,
            GuestLanguage::Rust,
            BridgeMode::Guest,
            output_dir.clone(),
        )
        .unwrap();
        let configured_target = environment_tool_bridge_target(
            &configured_ctx,
            &name,
            GuestLanguage::Rust,
            BridgeMode::Guest,
            output_dir,
        )
        .unwrap();

        assert_eq!(original_target.source, configured_target.source);
        let (
            BridgeSdkTargetSubject::Tool {
                definition: original_definition,
                ..
            },
            BridgeSdkTargetSubject::Tool {
                definition: configured_definition,
                ..
            },
        ) = (original_target.subject, configured_target.subject)
        else {
            panic!("ambient tool targets must contain tool definitions")
        };
        assert_eq!(original_definition, configured_definition);
    }

    #[test]
    async fn mcp_dependencies_require_resolved_metadata_before_consumer_build() {
        for language in GuestLanguage::iter() {
            let (application, _dir) = application_from_manifest(&format!(
                r#"
app: imported-tools
environments:
  local:
    server: local
mcp:
  imports:
    local:
      - url: https://tools.example/mcp
componentTemplates:
  {language}-test:
    guestLanguage: {language}
    componentWasm: consumer.wasm
components:
  app:consumer:
    templates: {language}-test
    dependencies:
      tools: [search]
"#,
                language = language.id()
            ));
            let app_ctx = crate::app::context::ApplicationContext::for_test(application);
            let build_config = crate::model::app::BuildConfig::default();
            let consumer = ComponentName("app:consumer".into());
            let scope = [consumer];
            let missing_execution = crate::app::build::BuildExecution::default();
            let missing = BuildContext::new(&app_ctx, &build_config, &missing_execution);
            let error = plan_dependency_guest_bridge_generation_for_components_lenient(
                &missing,
                &[],
                &scope,
            )
            .await
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Environment tool dependency 'search'")
            );
            let tools = [golem_client::model::McpResolvedTool {
                import_index: 1,
                upstream_name: "upstream-search".into(),
                digest: "projection-identity".into(),
                definition: tool("search"),
            }];
            let environment_tools = crate::app::context::ResolvedEnvironmentTools {
                environment_id: golem_common::model::environment::EnvironmentId::new(),
                ambient_tools: Vec::new(),
                mcp_tools: tools.into(),
                mcp_diagnostics: Vec::new(),
            };
            let execution = crate::app::build::BuildExecution::default()
                .with_environment_tools(environment_tools.clone());
            let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
            let plan =
                plan_dependency_guest_bridge_generation_for_components_lenient(&ctx, &[], &scope)
                    .await
                    .unwrap();
            assert_eq!(plan.targets.len(), 1);
            assert_eq!(plan.targets[0].subject.display_name(), "search");
            assert_eq!(plan.targets[0].target_language, language);
            assert_eq!(
                plan.targets[0].output_dir,
                ctx.application()
                    .dependency_tool_bridge_sdk_dir("search", language)
            );
        }
    }

    #[test]
    async fn ambient_tool_dependencies_use_resolved_environment_metadata() {
        let (application, _dir) = application_from_manifest(
            r#"
app: ambient-tools
environments:
  local:
    server: local
componentTemplates:
  rust-test:
    guestLanguage: rust
    componentWasm: consumer.wasm
components:
  app:consumer:
    templates: rust-test
    dependencies:
      tools: [native-search]
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let environment_tools = crate::app::context::ResolvedEnvironmentTools {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            ambient_tools: vec![ambient_tool("native-search")],
            mcp_tools: Vec::new(),
            mcp_diagnostics: Vec::new(),
        };
        let execution = crate::app::build::BuildExecution::default()
            .with_environment_tools(environment_tools.clone());
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
        let scope = [ComponentName("app:consumer".into())];

        let plan =
            plan_dependency_guest_bridge_generation_for_components_lenient(&ctx, &[], &scope)
                .await
                .unwrap();

        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].subject.display_name(), "native-search");
        assert!(matches!(
            &plan.targets[0].source,
            BridgeSdkTargetSource::AmbientNative {
                environment_id,
                version,
                metadata_version,
                manifest_source,
                ..
            } if *environment_id == environment_tools.environment_id
                && version == "1.0.0"
                && metadata_version == "1.0.0"
                && manifest_source.is_file()
        ));
    }

    #[test]
    fn validate_no_output_dir_collisions_rejects_nested_output_dirs() {
        let temp_dir = tempdir().unwrap();
        let parent_output_dir = temp_dir.path().join("bridge/alpha-client");
        let nested_output_dir = parent_output_dir.join("beta-client");

        let targets = vec![
            bridge_sdk_target("AlphaAgent", GuestLanguage::Rust, parent_output_dir),
            bridge_sdk_target("BetaAgent", GuestLanguage::TypeScript, nested_output_dir),
        ];

        assert!(validate_no_output_dir_collisions(&targets).is_err());
    }

    #[test]
    fn validate_no_output_dir_collisions_rejects_duplicate_output_dirs() {
        let temp_dir = tempdir().unwrap();
        let output_dir = temp_dir.path().join("bridge/alpha-client");

        let targets = vec![
            bridge_sdk_target_with_mode(
                "AlphaAgent",
                GuestLanguage::Rust,
                BridgeMode::External,
                output_dir.clone(),
            ),
            bridge_sdk_target_with_mode(
                "AlphaAgent",
                GuestLanguage::Rust,
                BridgeMode::Guest,
                output_dir,
            ),
        ];

        assert!(validate_no_output_dir_collisions(&targets).is_err());
    }

    #[test]
    fn deduplicate_bridge_targets_preserves_distinct_output_directories() {
        let temp_dir = tempdir().unwrap();
        let mut targets = vec![
            bridge_sdk_target_with_mode(
                "AlphaAgent",
                GuestLanguage::Rust,
                BridgeMode::Guest,
                temp_dir.path().join("manifest/alpha-agent-guest-client"),
            ),
            bridge_sdk_target_with_mode(
                "AlphaAgent",
                GuestLanguage::Rust,
                BridgeMode::Guest,
                temp_dir.path().join("repl/alpha-agent-guest-client"),
            ),
        ];

        deduplicate_bridge_targets(&mut targets);

        assert_eq!(targets.len(), 2);
    }

    #[test]
    fn deduplicate_bridge_targets_preserves_distinct_sources_for_collision_validation() {
        let output_dir = tempdir().unwrap().path().join("bridge/alpha-client");
        let mut targets = vec![
            bridge_sdk_target_with_mode(
                "AlphaAgent",
                GuestLanguage::Rust,
                BridgeMode::Guest,
                output_dir.clone(),
            ),
            BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(ComponentName("other-component".to_string())),
                subject: BridgeSdkTargetSubject::Agent(agent_type("AlphaAgent")),
                target_language: GuestLanguage::Rust,
                bridge_mode: BridgeMode::Guest,
                output_dir,
                rust_config: Default::default(),
            },
        ];

        deduplicate_bridge_targets(&mut targets);

        assert!(validate_no_output_dir_collisions(&targets).is_err());
    }

    #[test]
    async fn empty_bridge_plan_replaces_stale_repl_metadata() {
        let (application, _dir) = application_from_manifest(
            r#"
app: repl-metadata-test
environments:
  local:
    server: local
components:
  app:component:
    componentWasm: component.wasm
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let execution = crate::app::build::BuildExecution::default();
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
        let metadata_path = ctx
            .application()
            .repl_metadata_json(GuestLanguage::TypeScript);
        fs::write_str(&metadata_path, "stale").unwrap();
        let plan = BridgeGenerationPlan {
            targets: Vec::new(),
            repl_metadata_by_language: repl_metadata_for_targets(GuestLanguage::TypeScript, &[]),
        };

        execute_bridge_generation_plan(&ctx, plan, &[])
            .await
            .unwrap();

        let metadata: ReplMetadata =
            serde_json::from_str(&std::fs::read_to_string(metadata_path).unwrap()).unwrap();
        std::fs::remove_file(
            ctx.application()
                .repl_metadata_json(GuestLanguage::TypeScript),
        )
        .unwrap();
        std::fs::remove_file(
            ctx.application()
                .repl_cli_commands_metadata_json(GuestLanguage::TypeScript),
        )
        .unwrap();
        let repl_root = ctx.application().repl_root_dir(GuestLanguage::TypeScript);
        let _ = std::fs::remove_dir(&repl_root);
        if let Some(repl_dir) = repl_root.parent() {
            let _ = std::fs::remove_dir(repl_dir);
        }
        let _ = std::fs::remove_dir(ctx.application().temp_dir());
        assert!(metadata.agents.is_empty());
    }

    #[test]
    async fn repl_planning_without_a_target_language_returns_an_error() {
        let (application, _dir) = application_from_manifest(
            r#"
app: repl-language-test
environments:
  local:
    server: local
components:
  app:component:
    componentWasm: component.wasm
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let execution = crate::app::build::BuildExecution::default();
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
        let target = CustomBridgeSdkTarget {
            agent_type_names: HashSet::new(),
            target_language: None,
            output_dir: None,
            rust_config: Default::default(),
        };

        let error = plan_repl_bridge_generation_lenient(&ctx, &target)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "REPL bridge target requires a target language"
        );
    }

    #[test]
    fn validate_supported_bridge_targets_accepts_supported_guest_targets() {
        for language in GuestLanguage::iter() {
            let agent_target = bridge_sdk_target_with_mode(
                "AlphaAgent",
                language,
                BridgeMode::Guest,
                tempdir().unwrap().path().join("bridge/alpha-guest-client"),
            );
            let tool_target = BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(ComponentName("component".to_string())),
                subject: BridgeSdkTargetSubject::Tool {
                    definition: tool("MyTool"),
                    rpc_name: "MyTool".to_string(),
                },
                target_language: language,
                bridge_mode: BridgeMode::Guest,
                output_dir: tempdir()
                    .unwrap()
                    .path()
                    .join("bridge/my-tool-guest-client"),
                rust_config: Default::default(),
            };

            validate_supported_bridge_targets(&[agent_target, tool_target]).unwrap();
        }
    }

    #[test]
    fn rust_generator_configuration_is_rejected_for_non_rust_targets() {
        let mut target = bridge_sdk_target(
            "AlphaAgent",
            GuestLanguage::TypeScript,
            tempdir().unwrap().path().join("bridge/alpha-client"),
        );
        target.rust_config = RustBridgeGeneratorConfig::from_cli(
            &[".*=serde::Serialize".into()],
            &[],
            std::path::Path::new("/work"),
        )
        .unwrap();

        assert!(validate_supported_bridge_targets(&[target]).is_err());
    }

    #[test]
    fn bridge_sdk_support_matrix_matches_current_capabilities() {
        use GuestLanguage::*;
        let full = [TypeScript, Effect, Rust, Scala, MoonBit, Go];
        let capabilities: [(BridgeSdkTargetKind, BridgeMode, &[GuestLanguage]); 4] = [
            (BridgeSdkTargetKind::Agent, BridgeMode::External, &full),
            (BridgeSdkTargetKind::Agent, BridgeMode::Guest, &full),
            // No language generates external tool clients.
            (BridgeSdkTargetKind::Tool, BridgeMode::External, &[]),
            (BridgeSdkTargetKind::Tool, BridgeMode::Guest, &full),
        ];

        for (kind, mode, supported) in capabilities {
            for language in GuestLanguage::iter() {
                assert_eq!(
                    kind.supports(mode, language),
                    supported.contains(&language),
                    "{kind} {mode} bridge support for {language}"
                );
            }
        }
    }

    #[test]
    fn validate_supported_bridge_targets_reports_external_tool_mode_separately() {
        let target = BridgeSdkTarget {
            source: BridgeSdkTargetSource::local(ComponentName("component".to_string())),
            subject: BridgeSdkTargetSubject::Tool {
                definition: tool("MyTool"),
                rpc_name: "MyTool".to_string(),
            },
            target_language: GuestLanguage::Rust,
            bridge_mode: BridgeMode::External,
            output_dir: tempdir().unwrap().path().join("bridge/my-tool-client"),
            rust_config: Default::default(),
        };

        assert_eq!(
            validate_supported_bridge_targets(&[target])
                .unwrap_err()
                .to_string(),
            "external tool bridge SDKs are not supported yet"
        );
    }

    #[test]
    fn external_bridge_rejects_host_managed_method_types_before_touching_output() {
        let temp_dir = tempdir().unwrap();
        let output_dir = temp_dir.path().join("bridge/agent-client");
        std::fs::create_dir_all(&output_dir).unwrap();
        let sentinel = output_dir.join("sentinel");
        std::fs::write(&sentinel, "keep").unwrap();

        let mut target = bridge_sdk_target_with_mode(
            "Agent",
            GuestLanguage::Rust,
            BridgeMode::External,
            output_dir,
        );
        let agent = match &mut target.subject {
            BridgeSdkTargetSubject::Agent(agent) => agent,
            BridgeSdkTargetSubject::Tool { .. } => unreachable!(),
        };
        agent.methods.push(AgentMethodSchema {
            name: "forward".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([NamedField::user_supplied(
                "credentials",
                SchemaType::list(SchemaType::secret(Default::default())),
            )]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        });

        let error = validate_host_managed_bridge_targets(&[target])
            .unwrap_err()
            .to_string();
        assert!(error.contains("method `forward` input parameter `credentials`"));
        assert!(error.contains("host-managed capability `secret`"));
        assert!(sentinel.exists(), "preflight must not modify bridge output");
    }

    #[test]
    fn guest_bridge_allows_host_managed_method_inputs_and_outputs() {
        let mut target = bridge_sdk_target_with_mode(
            "Agent",
            GuestLanguage::Rust,
            BridgeMode::Guest,
            tempdir().unwrap().path().join("bridge/agent-client"),
        );
        let agent = match &mut target.subject {
            BridgeSdkTargetSubject::Agent(agent) => agent,
            BridgeSdkTargetSubject::Tool { .. } => unreachable!(),
        };
        agent.methods.push(AgentMethodSchema {
            name: "forward".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([NamedField::user_supplied(
                "credentials",
                SchemaType::secret(Default::default()),
            )]),
            output_schema: OutputSchema::Single(Box::new(SchemaType::permission_card(
                Default::default(),
            ))),
            http_endpoint: vec![],
            read_only: None,
        });

        validate_host_managed_bridge_targets(&[target]).unwrap();
    }

    #[test]
    fn guest_bridge_rejects_host_managed_constructor_and_configuration_types() {
        let mut constructor_target = bridge_sdk_target_with_mode(
            "Agent",
            GuestLanguage::Rust,
            BridgeMode::Guest,
            tempdir().unwrap().path().join("bridge/constructor-client"),
        );
        let constructor_agent = match &mut constructor_target.subject {
            BridgeSdkTargetSubject::Agent(agent) => agent,
            BridgeSdkTargetSubject::Tool { .. } => unreachable!(),
        };
        constructor_agent.constructor.input_schema =
            InputSchema::parameters([NamedField::user_supplied(
                "authorization",
                SchemaType::permission_card(Default::default()),
            )]);

        let error = validate_host_managed_bridge_targets(&[constructor_target])
            .unwrap_err()
            .to_string();
        assert!(error.contains("constructor parameter `authorization`"));
        assert!(error.contains("host-managed capability `permission-card`"));

        let mut config_target = bridge_sdk_target_with_mode(
            "Agent",
            GuestLanguage::Rust,
            BridgeMode::Guest,
            tempdir().unwrap().path().join("bridge/config-client"),
        );
        let config_agent = match &mut config_target.subject {
            BridgeSdkTargetSubject::Agent(agent) => agent,
            BridgeSdkTargetSubject::Tool { .. } => unreachable!(),
        };
        config_agent.config.push(AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            default_value: None,
            path: vec!["limits".to_string()],
            value_type: SchemaType::quota_token(Default::default()),
        });

        let error = validate_host_managed_bridge_targets(&[config_target])
            .unwrap_err()
            .to_string();
        assert!(error.contains("configuration `limits`"));
        assert!(error.contains("host-managed capability `quota-token`"));
    }

    #[test]
    fn bridge_preflight_allows_host_supplied_capabilities() {
        let mut target = bridge_sdk_target_with_mode(
            "Agent",
            GuestLanguage::Rust,
            BridgeMode::External,
            tempdir().unwrap().path().join("bridge/agent-client"),
        );
        let agent = match &mut target.subject {
            BridgeSdkTargetSubject::Agent(agent) => agent,
            BridgeSdkTargetSubject::Tool { .. } => unreachable!(),
        };
        agent.config.push(AgentConfigDeclarationSchema {
            source: AgentConfigSource::Secret,
            default_value: None,
            path: vec!["credentials".to_string()],
            value_type: SchemaType::secret(Default::default()),
        });

        validate_host_managed_bridge_targets(&[target]).unwrap();
    }

    #[test]
    fn dependency_guest_bridge_support_matches_matrix_for_agents_and_tools() {
        let component_name = ComponentName("component".to_string());
        let agent_dependency = ComponentDependency::Agent {
            component_name: component_name.clone(),
            agent_type_name: AgentTypeName("Agent".to_string()),
        };
        let tool_dependency = ComponentDependency::Tool {
            source: crate::model::app::SubjectSource::Local { component_name },
            tool_name: ToolName::try_from("tool").unwrap(),
        };

        // The dependency helper maps each dependency kind to its bridge target kind,
        // so its answer must track BridgeSdkTargetKind::supports for every language.
        for language in GuestLanguage::iter() {
            assert_eq!(
                supported_dependency_guest_bridge_target_language(&agent_dependency, language),
                BridgeSdkTargetKind::Agent.supports(BridgeMode::Guest, language),
            );
            assert_eq!(
                supported_dependency_guest_bridge_target_language(&tool_dependency, language),
                BridgeSdkTargetKind::Tool.supports(BridgeMode::Guest, language),
            );
        }
    }

    #[test]
    fn tool_guest_bridge_supported_language_names_match_supported_languages() {
        let expected = GuestLanguage::iter()
            .filter(|language| BridgeSdkTargetKind::Tool.supports(BridgeMode::Guest, *language))
            .map(|language| language.to_string())
            .join(", ");
        assert_eq!(
            BridgeSdkTargetKind::Tool.supported_language_names(BridgeMode::Guest),
            expected
        );
    }

    #[test]
    fn manifest_tool_matching_uses_declared_component_for_logical_name_and_wildcard() {
        let (application, _temp_dir) = application_with_duplicate_tool_exporters();
        let first = ComponentName("app:first".to_string());
        let second = ComponentName("app:second".to_string());

        for mut matchers in [BTreeSet::from(["echo".to_string()]), BTreeSet::new()] {
            let is_matching_all = matchers.is_empty();
            let mut targets = Vec::new();
            for component_name in [&first, &second] {
                collect_local_tool_manifest_targets_for_component(
                    &application,
                    component_name,
                    BridgeMode::Guest,
                    GuestLanguage::Rust,
                    &mut matchers,
                    is_matching_all,
                    false,
                    &[tool("echo")],
                    false,
                    &mut targets,
                )
                .unwrap();
            }

            assert_eq!(
                targets
                    .iter()
                    .filter_map(|target| target.source.component_name())
                    .collect::<Vec<_>>(),
                vec![&second]
            );
        }

        let mut explicit_component_targets = Vec::new();
        collect_local_tool_manifest_targets_for_component(
            &application,
            &first,
            BridgeMode::Guest,
            GuestLanguage::Rust,
            &mut BTreeSet::new(),
            false,
            true,
            &[tool("echo")],
            false,
            &mut explicit_component_targets,
        )
        .unwrap();
        assert!(explicit_component_targets.is_empty());
    }

    #[test]
    fn explicit_release_declaration_replaces_the_local_tool_in_bridge_selection() {
        let (application, _temp_dir) = application_from_manifest(indoc! {r#"
            app: bridge-test

            environments:
              local:
                server: local

            components:
              app:provider:
                componentWasm: provider.wasm

            tools:
              echo:
                release:
                  releaseId: 00000000-0000-0000-0000-000000000001
        "#});
        let component_name = ComponentName("app:provider".to_string());

        let mut targets = Vec::new();
        collect_local_tool_manifest_targets_for_component(
            &application,
            &component_name,
            BridgeMode::Guest,
            GuestLanguage::Rust,
            &mut BTreeSet::new(),
            true,
            false,
            &[tool("echo")],
            false,
            &mut targets,
        )
        .unwrap();
        assert!(targets.is_empty());
    }

    #[test]
    async fn local_alias_bridge_plans_keep_the_declaration_and_selected_definition_names() {
        let (application, _dir) = application_from_manifest(indoc! {r#"
            app: alias-bridge
            environments:
              local:
                server: local
                tools:
                  defaults: []
            componentTemplates:
              consumer:
                guestLanguage: rust
            components:
              app:provider:
                componentWasm: provider.wasm
              app:consumer:
                componentWasm: consumer.wasm
                templates: consumer
                dependencies:
                  tools: [report-west]
            tools:
              report-west:
                component: app:provider
                tool: report
            bridge:
              rust:
                internal:
                  tools: ["*"]
        "#});
        let provider = ComponentName("app:provider".into());
        let consumer = ComponentName("app:consumer".into());
        crate::fs::write(application.component(&provider).wasm(), b"").unwrap();
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let config = crate::model::app::BuildConfig::default();
        let execution = crate::app::build::BuildExecution::default();
        let ctx = BuildContext::new(&app_ctx, &config, &execution);
        let metadata = BTreeMap::from([
            (
                provider.clone(),
                ExtractedComponentMetadata {
                    oplog_processor_config: None,
                    agent_types: vec![],
                    tools: vec![tool("report"), tool("audit")],
                    tool_middlewares: vec![],
                },
            ),
            (
                consumer.clone(),
                ExtractedComponentMetadata {
                    oplog_processor_config: None,
                    agent_types: vec![],
                    tools: vec![],
                    tool_middlewares: vec![],
                },
            ),
        ]);
        for (component, metadata) in &metadata {
            ctx.store_extracted_component_metadata(component.clone(), metadata.clone());
        }
        let dependency = plan_dependency_guest_bridge_generation_for_components_lenient(
            &ctx,
            std::slice::from_ref(&provider),
            std::slice::from_ref(&consumer),
        )
        .await
        .unwrap();
        assert_eq!(dependency.targets.len(), 1);
        assert!(matches!(&dependency.targets[0].subject,
            BridgeSdkTargetSubject::Tool { definition, rpc_name }
            if rpc_name == "report-west" && definition.name() == Some("report")));
        validate_dependency_tool_bridge_presentations(&ctx, &metadata, &dependency.targets)
            .unwrap();

        let manifest = plan_explicit_manifest_guest_bridge_generation_for_components_lenient(
            &ctx,
            &[provider],
        )
        .await
        .unwrap();
        assert_eq!(manifest.targets.len(), 3);
        let names = manifest
            .targets
            .iter()
            .map(|target| target.subject.display_name())
            .collect::<BTreeSet<_>>();
        assert_eq!(names, BTreeSet::from(["audit", "report", "report-west"]));
        validate_dependency_tool_bridge_presentations(&ctx, &metadata, &manifest.targets).unwrap();
    }

    #[test]
    fn manifest_aliases_select_remote_middleware_for_the_declared_component() {
        use crate::app::build::plan::bridge_dependencies::BridgeDependencyId;

        for (matcher, needs_middleware) in [
            ("report-west", true),
            ("*", true),
            ("app:provider", true),
            ("report", false),
            ("app:other", false),
        ] {
            let (application, _dir) = application_from_manifest(&format!(
                r#"
app: alias-middleware
environments:
  local:
    server: local
    tools:
      defaults: []
components:
  app:provider:
    componentWasm: provider.wasm
  app:other:
    componentWasm: other.wasm
tools:
  report-west:
    component: app:provider
    tool: report
    middleware: [audit]
  middleware:
    audit:
      release:
        releaseId: 00000000-0000-0000-0000-000000000001
bridge:
  rust:
    internal:
      tools: [{matcher:?}]
"#
            ));
            let app_ctx = crate::app::context::ApplicationContext::for_test(application);
            let config = crate::model::app::BuildConfig::default();
            let execution = crate::app::build::BuildExecution::default();
            let ctx = BuildContext::new(&app_ctx, &config, &execution);
            let plan = crate::app::build::plan::plan_build(&ctx, true).unwrap();
            let metadata = ["app:provider", "app:other"]
                .into_iter()
                .map(|name| {
                    (
                        ComponentName(name.into()),
                        ExtractedComponentMetadata {
                            oplog_processor_config: None,
                            agent_types: vec![],
                            tools: vec![tool("report")],
                            tool_middlewares: vec![],
                        },
                    )
                })
                .collect();
            let selected = plan
                .bridge_dependencies()
                .selected(
                    &app_ctx,
                    app_ctx.selected_component_names(),
                    &metadata,
                    None,
                    plan.bridge_dependency_limits(),
                )
                .unwrap();
            assert_eq!(
                selected.contains(&BridgeDependencyId::Middleware("audit".try_into().unwrap())),
                needs_middleware,
                "matcher {matcher}"
            );
        }
    }

    fn bridge_sdk_target(
        agent_type_name: &str,
        target_language: GuestLanguage,
        output_dir: impl Into<std::path::PathBuf>,
    ) -> BridgeSdkTarget {
        bridge_sdk_target_with_mode(
            agent_type_name,
            target_language,
            BridgeMode::External,
            output_dir,
        )
    }

    fn bridge_sdk_target_with_mode(
        agent_type_name: &str,
        target_language: GuestLanguage,
        bridge_mode: BridgeMode,
        output_dir: impl Into<std::path::PathBuf>,
    ) -> BridgeSdkTarget {
        BridgeSdkTarget {
            source: BridgeSdkTargetSource::local(ComponentName("component".to_string())),
            subject: BridgeSdkTargetSubject::Agent(agent_type(agent_type_name)),
            target_language,
            bridge_mode,
            output_dir: output_dir.into(),
            rust_config: Default::default(),
        }
    }

    fn agent_type(type_name: &str) -> AgentTypeSchema {
        AgentTypeSchema {
            kind: golem_common::schema::agent::AgentTypeKind::Regular,
            type_name: AgentTypeName(type_name.to_string()),
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![]),
            },
            methods: vec![],
            dependencies: vec![],
            mode: AgentMode::Ephemeral,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config: vec![],
            a2a: None,
        }
    }

    fn tool(name: &str) -> Tool {
        Tool {
            version: "1.0.0".to_string(),
            requires_filesystem: false,
            http_mount: None,
            commands: CommandTree {
                nodes: vec![CommandNode {
                    name: name.to_string(),
                    aliases: vec![],
                    doc: Doc::default(),
                    http: None,
                    globals: Globals::default(),
                    subcommands: vec![],
                    body: None,
                }],
            },
            schema: SchemaGraph::empty(),
        }
    }

    fn presenting_adapter() -> ToolMiddleware {
        ToolMiddleware {
            name: "adapter".to_string(),
            version: "1.0.0".to_string(),
            aliases: vec![],
            doc: Doc::default(),
            scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                presented: tool("presented"),
                expected: None,
            })),
            skip_on_cache_hit: false,
            parameter_schema: SchemaGraph::empty(),
        }
    }

    #[test]
    async fn generated_clients_present_remote_and_environment_tools_using_installed_middleware() {
        for (language, remote) in ["rust", "ts", "effect", "scala", "moonbit", "go"]
            .into_iter()
            .flat_map(|language| [false, true].map(|remote| (language, remote)))
        {
            let declaration = if remote {
                "    release:\n      releaseId: 00000000-0000-0000-0000-000000000001\n"
            } else {
                "    component: app:provider\n"
            };
            let (application, _dir) = application_from_manifest(&format!(
                r#"
app: installed-presentation
environments:
  local:
    server: local
componentTemplates:
  consumer:
    guestLanguage: {language}
    componentWasm: consumer.wasm
components:
  app:provider:
    componentWasm: provider.wasm
  app:consumer:
    templates: consumer
    dependencies:
      tools: [search]
tools:
  search:
    middleware:
      - name: adapter
{declaration}  middleware:
    adapter:
      release:
        releaseId: 00000000-0000-0000-0000-000000000002
"#,
            ));
            let middleware_reference = application
                .remote_tool_middleware_release_references()
                .next()
                .unwrap()
                .1
                .to_release_reference()
                .unwrap();
            let grant_json = |name: &str,
                              release_id: &str,
                              definition: serde_json::Value,
                              id_field: &str| {
                let mut grant = serde_json::json!({
                    "id": "00000000-0000-0000-0000-000000000003",
                    "environmentId": "00000000-0000-0000-0000-000000000004",
                    "protected": false, "automatic": true, "followCoordinates": false,
                    "lifecycle": "active",
                    "createdAt": "2026-01-01T00:00:00Z", "stateChangedAt": "2026-01-01T00:00:00Z",
                    "createdBy": "00000000-0000-0000-0000-000000000005",
                    "stateChangedBy": "00000000-0000-0000-0000-000000000005"
                });
                grant[id_field] = serde_json::json!(release_id);
                serde_json::json!({
                    "grant": grant,
                    "release": {
                        "id": release_id, "name": name, "version": "1.0.0", "definition": definition,
                        "metadataVersion": "1.0.0",
                        "metadataDigest": golem_common::model::diff::Hash::default(),
                        "sourceDigest": golem_common::model::diff::Hash::default()
                    },
                    "releaseOwner": {
                        "id": "00000000-0000-0000-0000-000000000005",
                        "name": "publisher", "email": "publisher@example.com"
                    }
                })
            };
            let mut middleware_grants =
                crate::command_handler::ResolvedToolMiddlewareGrants::default();
            middleware_grants.insert(
                middleware_reference,
                serde_json::from_value(grant_json(
                    "adapter",
                    "00000000-0000-0000-0000-000000000002",
                    serde_json::to_value(presenting_adapter()).unwrap(),
                    "toolMiddlewareReleaseId",
                ))
                .unwrap(),
            );
            let mut tool_grants = crate::model::tool_release::ResolvedToolGrants::default();
            if remote {
                let reference = application
                    .remote_release_references()
                    .next()
                    .unwrap()
                    .1
                    .to_release_reference()
                    .unwrap();
                tool_grants.insert(
                    reference,
                    serde_json::from_value(grant_json(
                        "search",
                        "00000000-0000-0000-0000-000000000001",
                        serde_json::to_value(tool("search")).unwrap(),
                        "toolReleaseId",
                    ))
                    .unwrap(),
                );
            }
            let app_ctx = crate::app::context::ApplicationContext::for_test(application);
            let build_config = crate::model::app::BuildConfig::default();
            let execution = crate::app::build::BuildExecution::with_resolved_grants(
                tool_grants.clone(),
                middleware_grants.clone(),
            );
            let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
            let provider = ComponentName("app:provider".into());
            if !remote {
                crate::fs::write(ctx.application().component(&provider).wasm(), b"").unwrap();
                ctx.store_extracted_component_metadata(
                    ComponentName("app:provider".into()),
                    ExtractedComponentMetadata {
                        oplog_processor_config: None,
                        agent_types: vec![],
                        tools: vec![tool("search")],
                        tool_middlewares: vec![],
                    },
                );
            }
            let plan = plan_dependency_guest_bridge_generation_for_components_lenient(
                &ctx,
                std::slice::from_ref(&provider),
                &[ComponentName("app:consumer".into())],
            )
            .await
            .unwrap();

            assert_eq!(plan.targets.len(), 1);
            assert!(
                matches!(&plan.targets[0].subject,
                    BridgeSdkTargetSubject::Tool { definition, rpc_name }
                    if definition == &tool("presented") && rpc_name == "search"
                ),
                "language={language}, remote={remote}: {:?}",
                plan.targets[0]
            );
        }
    }

    #[test]
    async fn unqualified_middleware_uses_known_presentation_and_rejects_later_ambiguity() {
        let (application, _dir) = application_from_manifest(
            r#"
app: partial-discovery
environments:
  local:
    server: local
componentTemplates:
  consumer:
    guestLanguage: rust
    componentWasm: consumer.wasm
components:
  app:provider:
    componentWasm: provider.wasm
  app:consumer:
    templates: consumer
    dependencies:
      tools: [search]
  app:first:
    componentWasm: first.wasm
  app:second:
    componentWasm: second.wasm
tools:
  search:
    component: app:provider
    middleware: [adapter]
  middleware:
    adapter: {}
    qualified-adapter:
      component: app:first
"#,
        );
        let app_ctx = crate::app::context::ApplicationContext::for_test(application);
        let build_config = crate::model::app::BuildConfig::default();
        let execution = crate::app::build::BuildExecution::default();
        let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
        let provider = ComponentName("app:provider".into());
        crate::fs::write(ctx.application().component(&provider).wasm(), b"").unwrap();
        ctx.store_extracted_component_metadata(
            ComponentName("app:provider".into()),
            ExtractedComponentMetadata {
                oplog_processor_config: None,
                agent_types: vec![],
                tools: vec![tool("search")],
                tool_middlewares: vec![],
            },
        );
        let mut adapter = presenting_adapter();
        adapter.aliases.push("qualified-adapter".into());
        ctx.store_extracted_component_metadata(
            ComponentName("app:first".into()),
            ExtractedComponentMetadata {
                agent_types: vec![],
                tools: vec![],
                tool_middlewares: vec![adapter],
                oplog_processor_config: None,
            },
        );
        let plan = plan_dependency_guest_bridge_generation_for_components_lenient(
            &ctx,
            std::slice::from_ref(&provider),
            &[ComponentName("app:consumer".into())],
        )
        .await
        .unwrap();
        let mut metadata = ctx.extracted_metadata();
        let incomplete =
            validate_dependency_tool_bridge_presentations(&ctx, &metadata, &plan.targets)
                .unwrap_err();
        assert!(
            incomplete.to_string().contains("app:second"),
            "{incomplete:#}"
        );
        for name in ["app:consumer", "app:second"] {
            metadata.insert(
                ComponentName(name.into()),
                ExtractedComponentMetadata {
                    agent_types: vec![],
                    tools: vec![],
                    tool_middlewares: vec![],
                    oplog_processor_config: None,
                },
            );
        }
        validate_dependency_tool_bridge_presentations(&ctx, &metadata, &plan.targets).unwrap();
        ctx.store_extracted_component_metadata(
            ComponentName("app:second".into()),
            ExtractedComponentMetadata {
                agent_types: vec![],
                tools: vec![],
                tool_middlewares: vec![presenting_adapter()],
                oplog_processor_config: None,
            },
        );
        assert!(
            plan_dependency_guest_bridge_generation_for_components_lenient(
                &ctx,
                std::slice::from_ref(&provider),
                &[ComponentName("app:consumer".into())],
            )
            .await
            .is_err(),
            "discovering the second provider must reject the ambiguous middleware"
        );
        assert_eq!(plan.targets.len(), 1);
        assert!(
            matches!(&plan.targets[0].subject, BridgeSdkTargetSubject::Tool { definition, rpc_name } if definition == &tool("presented") && rpc_name == "search")
        );
    }

    #[test]
    async fn dependency_tool_bridges_wait_for_local_middleware_for_every_sdk() {
        for language in ["rust", "ts", "effect", "scala", "moonbit", "go"] {
            for declaration in ["{ component: app:middleware }", "{}"] {
                let (application, _dir) = application_from_manifest(&format!(
                    r#"
app: local-middleware
environments:
  local:
    server: local
componentTemplates:
  consumer:
    guestLanguage: {language}
    componentWasm: consumer.wasm
components:
  app:provider:
    componentWasm: provider.wasm
  app:consumer:
    templates: consumer
    dependencies:
      tools: [search]
  app:middleware:
    componentWasm: middleware.wasm
tools:
  search:
    component: app:provider
    middleware: [adapter]
  middleware:
    adapter: {declaration}
bridge:
  {language}:
    internal:
      tools: [search]
"#
                ));
                let app_ctx = crate::app::context::ApplicationContext::for_test(application);
                let build_config = crate::model::app::BuildConfig::default();
                let execution = crate::app::build::BuildExecution::default();
                let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
                let provider = ComponentName("app:provider".into());
                crate::fs::write(ctx.application().component(&provider).wasm(), b"").unwrap();
                ctx.store_extracted_component_metadata(
                    ComponentName("app:provider".into()),
                    ExtractedComponentMetadata {
                        oplog_processor_config: None,
                        agent_types: vec![],
                        tools: vec![tool("search")],
                        tool_middlewares: vec![],
                    },
                );
                let plan = plan_dependency_guest_bridge_generation_for_components_lenient(
                    &ctx,
                    std::slice::from_ref(&provider),
                    &[ComponentName("app:consumer".into())],
                )
                .await
                .unwrap();
                assert!(
                    plan.targets.is_empty(),
                    "{language}: generated before local middleware discovery"
                );
                let missing =
                    plan_explicit_manifest_guest_bridge_generation_for_components_lenient(
                        &ctx,
                        std::slice::from_ref(&provider),
                    )
                    .await
                    .unwrap_err();
                assert!(
                    missing
                        .to_string()
                        .contains("middleware metadata is unavailable"),
                    "{missing:#}"
                );
                let mut metadata = ctx
                    .application()
                    .component_names()
                    .map(|name| {
                        (
                            name.clone(),
                            ExtractedComponentMetadata {
                                agent_types: vec![],
                                tools: vec![],
                                tool_middlewares: vec![],
                                oplog_processor_config: None,
                            },
                        )
                    })
                    .collect::<BTreeMap<_, _>>();
                metadata
                    .get_mut(&ComponentName("app:provider".into()))
                    .unwrap()
                    .tools
                    .push(tool("search"));
                metadata
                    .get_mut(&ComponentName("app:middleware".into()))
                    .unwrap()
                    .tool_middlewares
                    .push(presenting_adapter());
                for (name, value) in &metadata {
                    ctx.store_extracted_component_metadata(name.clone(), value.clone());
                }
                let plan = plan_dependency_guest_bridge_generation_for_components_lenient(
                    &ctx,
                    std::slice::from_ref(&provider),
                    &[ComponentName("app:consumer".into())],
                )
                .await
                .unwrap();
                assert_eq!(
                    plan.targets.len(),
                    1,
                    "{language}: provider metadata did not unlock the client"
                );
                assert_eq!(
                    plan.targets[0].target_language,
                    ctx.application()
                        .component(&ComponentName("app:consumer".into()))
                        .guest_language()
                        .unwrap()
                );
                assert!(
                    matches!(&plan.targets[0].subject, BridgeSdkTargetSubject::Tool { definition, rpc_name } if definition == &tool("presented") && rpc_name == "search")
                );
                let manifest_plan =
                    plan_explicit_manifest_guest_bridge_generation_for_components_lenient(
                        &ctx,
                        std::slice::from_ref(&provider),
                    )
                    .await
                    .unwrap();
                assert_eq!(manifest_plan.targets.len(), 1);
                assert!(
                    matches!(&manifest_plan.targets[0].subject, BridgeSdkTargetSubject::Tool { definition, rpc_name } if definition == &tool("presented") && rpc_name == "search")
                );
                assert_eq!(
                    manifest_plan.targets[0].output_dir,
                    plan.targets[0].output_dir
                );
                let bindings = ctx.application().environment_tool_bindings().unwrap();
                let required =
                    local_tool_middleware_components(&ctx, bindings.get("search"), &metadata)
                        .unwrap();
                assert!(
                    required.is_empty()
                        || required == BTreeSet::from([ComponentName("app:middleware".into())])
                );
                let mut unrelated = presenting_adapter();
                unrelated.name = "other".into();
                unrelated.aliases = vec!["adapter".into()];
                unrelated.scope =
                    ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                        presented: tool("wrong-provider"),
                        expected: None,
                    }));
                metadata
                    .get_mut(&ComponentName("app:consumer".into()))
                    .unwrap()
                    .tool_middlewares
                    .push(unrelated);
                for (name, value) in metadata {
                    ctx.store_extracted_component_metadata(name, value);
                }
                let selected = plan_dependency_guest_bridge_generation_for_components_lenient(
                    &ctx,
                    std::slice::from_ref(&provider),
                    &[ComponentName("app:consumer".into())],
                )
                .await;
                if declaration == "{}" {
                    assert!(
                        selected
                            .unwrap_err()
                            .to_string()
                            .contains("ambiguous providers")
                    );
                } else {
                    let selected = selected.unwrap();
                    assert!(
                        matches!(&selected.targets[0].subject, BridgeSdkTargetSubject::Tool { definition, .. } if definition == &tool("presented"))
                    );
                }
            }
        }
    }

    #[test]
    fn dependency_tool_bridges_share_declaration_presentation_with_nested_callers() {
        for owner in ["baseline", "nested-agent", "nested-baseline", "agent-rpc"] {
            let nested = owner != "baseline";
            let dependency = if owner == "agent-rpc" {
                "agents: [app:consumer/Consumer]"
            } else {
                "tools: [app:consumer/wrapper]"
            };
            let (application, _dir) = application_from_manifest(&format!(
                r#"
app: inherited-owners
environments:
  local:
    server: local
componentTemplates:
  consumer:
    guestLanguage: ts
  owner:
    guestLanguage: go
components:
  app:provider:
    componentWasm: provider.wasm
  app:consumer:
    templates: consumer
    componentWasm: consumer.wasm
    tools: [search]
    dependencies:
      tools: [search]
  app:owner:
    templates: owner
    componentWasm: owner.wasm
    tools: [search]
    dependencies:
      {dependency}
  app:middleware:
    componentWasm: middleware.wasm
tools:
  search:
    component: app:provider
    middleware: [adapter]
  wrapper:
    component: app:consumer
  middleware:
    adapter:
      component: app:middleware
"#,
            ));
            let app_ctx = crate::app::context::ApplicationContext::for_test(application);
            let config = crate::model::app::BuildConfig::default();
            let execution = crate::app::build::BuildExecution::default();
            let ctx = BuildContext::new(&app_ctx, &config, &execution);
            let target = BridgeSdkTarget {
                source: BridgeSdkTargetSource::local(ComponentName("app:provider".into())),
                subject: BridgeSdkTargetSubject::Tool {
                    definition: tool("presented"),
                    rpc_name: "search".into(),
                },
                target_language: GuestLanguage::TypeScript,
                bridge_mode: BridgeMode::Guest,
                output_dir: "generated".into(),
                rust_config: Default::default(),
            };
            let mut extracted = BTreeMap::from([
                (
                    ComponentName("app:provider".into()),
                    ExtractedComponentMetadata {
                        oplog_processor_config: None,
                        agent_types: vec![],
                        tools: vec![tool("search")],
                        tool_middlewares: vec![],
                    },
                ),
                (
                    ComponentName("app:consumer".into()),
                    ExtractedComponentMetadata {
                        oplog_processor_config: None,
                        agent_types: if owner == "agent-rpc" {
                            vec![agent_type("Consumer")]
                        } else {
                            vec![]
                        },
                        tools: vec![tool("wrapper")],
                        tool_middlewares: vec![],
                    },
                ),
                (
                    ComponentName("app:middleware".into()),
                    ExtractedComponentMetadata {
                        agent_types: vec![],
                        tools: vec![],
                        tool_middlewares: vec![presenting_adapter()],
                        oplog_processor_config: None,
                    },
                ),
            ]);
            if nested {
                extracted.insert(
                    ComponentName("app:owner".into()),
                    ExtractedComponentMetadata {
                        oplog_processor_config: None,
                        agent_types: if owner == "nested-baseline" {
                            vec![]
                        } else {
                            vec![agent_type("Owner")]
                        },
                        tools: if owner == "nested-baseline" {
                            vec![tool("outer")]
                        } else {
                            vec![]
                        },
                        tool_middlewares: vec![],
                    },
                );
            }
            let result = validate_dependency_tool_bridge_presentations(&ctx, &extracted, &[target]);
            assert!(result.is_ok(), "{owner}: {result:?}");
        }
    }

    #[test]
    async fn dependency_tool_bridges_validate_declaration_presentation_for_every_sdk() {
        for language in ["rust", "ts", "effect", "scala", "moonbit", "go"] {
            for (binding, allowed) in [
                ("[adapter]", true),
                ("[transparent, adapter]", true),
                ("[adapter, transparent]", true),
                ("[]", false),
                ("[transparent]", false),
            ] {
                for artifact_less in [false, true] {
                    let (application, _dir) = application_from_manifest(&format!(
                        r#"
app: consumer-bindings
environments:
  local:
    server: local
componentTemplates:
  consumer:
    guestLanguage: {language}
components:
  app:provider:
    componentWasm: provider.wasm
  app:first:
    templates: consumer
    componentWasm: first.wasm
    tools: [search]
    dependencies:
      tools: [search]
  app:second:
    templates: consumer
    componentWasm: second.wasm
    tools: [search]
    dependencies:
      tools: [search]
  app:middleware:
    componentWasm: middleware.wasm
tools:
  search:
    component: app:provider
    middleware: {binding}
  middleware:
    adapter:
      component: app:middleware
    transparent:
      component: app:middleware
agents:
  First:
    tools: [search]
"#
                    ));
                    let app_ctx = crate::app::context::ApplicationContext::for_test(application);
                    let build_config = crate::model::app::BuildConfig::default();
                    let execution = crate::app::build::BuildExecution::default();
                    let ctx = BuildContext::new(&app_ctx, &build_config, &execution);
                    let provider = ComponentName("app:provider".into());
                    crate::fs::write(ctx.application().component(&provider).wasm(), b"").unwrap();
                    let target = BridgeSdkTarget {
                        source: BridgeSdkTargetSource::local(ComponentName("app:provider".into())),
                        subject: BridgeSdkTargetSubject::Tool {
                            definition: tool("presented"),
                            rpc_name: "search".into(),
                        },
                        target_language: ctx
                            .application()
                            .component(&ComponentName("app:first".into()))
                            .guest_language()
                            .unwrap(),
                        bridge_mode: BridgeMode::Guest,
                        output_dir: "generated".into(),
                        rust_config: Default::default(),
                    };
                    let mut transparent = presenting_adapter();
                    transparent.name = "transparent".into();
                    transparent.scope = ToolMiddlewareScope::Universal;
                    let metadata = |agent| ExtractedComponentMetadata {
                        agent_types: vec![agent_type(agent)],
                        tools: vec![],
                        tool_middlewares: vec![],
                        oplog_processor_config: None,
                    };
                    let mut extracted = BTreeMap::from([
                        (
                            ComponentName("app:provider".into()),
                            ExtractedComponentMetadata {
                                oplog_processor_config: None,
                                agent_types: vec![],
                                tools: vec![tool("search")],
                                tool_middlewares: vec![],
                            },
                        ),
                        (ComponentName("app:first".into()), metadata("First")),
                        (ComponentName("app:second".into()), metadata("Second")),
                        (
                            ComponentName("app:middleware".into()),
                            ExtractedComponentMetadata {
                                agent_types: vec![],
                                tools: vec![],
                                tool_middlewares: vec![presenting_adapter(), transparent],
                                oplog_processor_config: None,
                            },
                        ),
                    ]);
                    if artifact_less {
                        extracted.remove(&ComponentName("app:first".into()));
                    }
                    for (component, metadata) in &extracted {
                        ctx.store_extracted_component_metadata(component.clone(), metadata.clone());
                    }
                    for caller in ["app:first", "app:second"] {
                        let plan = plan_dependency_guest_bridge_generation_for_components_lenient(
                            &ctx,
                            std::slice::from_ref(&provider),
                            &[ComponentName(caller.into())],
                        )
                        .await
                        .unwrap();
                        assert_eq!(plan.targets.len(), 1, "{language}: {caller}");
                        let expected = tool(if allowed { "presented" } else { "search" });
                        assert!(
                            matches!(&plan.targets[0].subject, BridgeSdkTargetSubject::Tool { definition, rpc_name } if definition == &expected && rpc_name == "search"),
                            "{language}: {caller} with {binding}"
                        );
                        validate_dependency_tool_bridge_presentations(
                            &ctx,
                            &extracted,
                            &plan.targets,
                        )
                        .unwrap();
                    }
                    let result = validate_dependency_tool_bridge_presentations(
                        &ctx,
                        &extracted,
                        std::slice::from_ref(&target),
                    );
                    assert_eq!(
                        result.is_ok(),
                        allowed,
                        "language={language}, artifact_less={artifact_less}, binding={binding}: {result:?}"
                    );
                    if let Err(error) = result {
                        let diagnostic = error.to_string();
                        for expected in ["search", "declaration", "generated"] {
                            assert!(diagnostic.contains(expected), "{diagnostic}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn generated_client_middleware_resolution_honors_requested_version() {
        let installation = ToolMiddlewareInstallation {
            name: "adapter".try_into().unwrap(),
            version: Some("2.0.0".to_string()),
            parameters: golem_common::base_model::json::NormalizedJsonValue::new(
                serde_json::json!({}),
            ),
            account: None,
            secret_keys_readable: None,
            secret_keys_revealable: None,
            filesystem_access: Default::default(),
        };
        let definition = ToolMiddleware {
            name: "adapter".to_string(),
            version: "1.0.0".to_string(),
            aliases: vec![],
            doc: Doc::default(),
            scope: ToolMiddlewareScope::Monomorphic(Box::new(MonomorphicToolMiddlewareScope {
                presented: tool("presented"),
                expected: None,
            })),
            skip_on_cache_hit: false,
            parameter_schema: SchemaGraph::empty(),
        };

        assert!(find_middleware_definition(&installation, &[definition]).is_err());
    }

    fn ambient_tool(name: &str) -> golem_common::model::deployment::DeploymentPlanAmbientToolEntry {
        golem_common::model::deployment::DeploymentPlanAmbientToolEntry {
            release_id: golem_common::model::tool_release::ToolReleaseId::new(),
            name: ToolName::try_from(name).unwrap(),
            version: golem_common::model::deployment::ToolVersion("1.0.0".into()),
            source_digest: golem_common::model::diff::Hash::default(),
            owner_account_id: golem_common::model::account::AccountId::new(),
            owner_account_email: golem_common::model::account::AccountEmail::new(
                "native@example.com",
            ),
            metadata_version: golem_common::model::deployment::ToolMetadataVersion("1.0.0".into()),
            metadata_digest: golem_common::model::diff::Hash::default(),
            definition: tool(name),
            provision: golem_common::model::tool::ToolProvisionConfig::default(),
            environment_binding: golem_common::model::tool::ToolBindingInput::default(),
        }
    }

    fn application_with_duplicate_tool_exporters() -> (Application, TempDir) {
        application_from_manifest(indoc! {r#"
            app: bridge-test

            environments:
              local:
                server: local

            components:
              app:first:
                componentWasm: first.wasm
              app:second:
                componentWasm: second.wasm

            tools:
              echo:
                component: app:second
        "#})
    }

    fn application_from_manifest(contents: &str) -> (Application, TempDir) {
        let temp_dir = tempdir().unwrap();
        let manifest = temp_dir.path().join("golem.yaml");
        crate::fs::write(&manifest, contents).unwrap();

        let raw_apps = vec![app_raw::ApplicationWithSource::from_yaml_file(&manifest).unwrap()];
        let (preload, warns, errors) = Application::preload_from_raw_apps(&raw_apps).into_product();
        assert!(warns.is_empty(), "{}", warns.join("\n"));
        assert!(errors.is_empty(), "{}", errors.join("\n"));
        let ApplicationPreload {
            application_name,
            environments,
            local_server,
            version: _,
        } = preload.unwrap();

        let (application, warns, errors) = Application::from_raw_apps(
            temp_dir.path().to_path_buf(),
            application_name,
            environments,
            local_server,
            ComponentPresetSelector {
                environment: "local".parse().unwrap(),
                presets: Vec::new(),
            },
            raw_apps,
        )
        .into_product();
        assert!(warns.is_empty(), "{}", warns.join("\n"));
        assert!(errors.is_empty(), "{}", errors.join("\n"));

        (application.unwrap(), temp_dir)
    }
}

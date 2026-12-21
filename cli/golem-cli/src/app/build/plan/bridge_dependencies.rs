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

use super::{BuildEffect, BuildPlanLimits, BuildStage};
use crate::app::build::gen_bridge::component_tool_declarations;
use crate::app::context::{ApplicationContext, BuildContext, ResolvedEnvironmentTools};
use crate::model::app::{ComponentDependency, EnvironmentToolBridgeRequests, SubjectSource};
use crate::model::cascade::property::tool_bindings::ToolBindingState;
use anyhow::ensure;
use golem_common::model::agent::extraction::ExtractedComponentMetadata;
use golem_common::model::component::ComponentName;
use golem_common::model::environment::EnvironmentName;
use golem_common::model::tool::ToolName;
use golem_common::model::tool_middleware::ToolMiddlewareName;
use golem_common::model::tool_middleware_release::ToolMiddlewareReleaseReference;
use golem_common::model::tool_release::ToolReleaseReference;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum BridgeDependencyId {
    Tool(ToolName),
    Middleware(ToolMiddlewareName),
    EnvironmentTools,
}

#[derive(Clone, Debug)]
pub enum BridgeDependencyOperation {
    ToolRelease(ToolReleaseReference),
    MiddlewareRelease(ToolMiddlewareReleaseReference),
    EnvironmentTools {
        names: BTreeSet<String>,
        wildcard: bool,
        mcp_imports: Vec<(usize, Option<String>)>,
    },
}

#[derive(Clone, Debug)]
pub struct BridgeDependencyAction {
    pub operation: BridgeDependencyOperation,
    pub effects: BTreeSet<BuildEffect>,
}

#[derive(Clone, Debug)]
struct MiddlewareInput {
    tool: String,
    middleware: BTreeSet<ToolMiddlewareName>,
}

/// Fixed resolver operations and their selection inputs. Metadata selects entries;
/// it cannot add release references, imports, or resolver operations.
#[derive(Clone, Debug, Default)]
pub struct BridgeDependencyPlan {
    environment: Option<EnvironmentName>,
    entries: BTreeMap<BridgeDependencyId, BridgeDependencyAction>,
    dependencies: BTreeMap<ComponentName, BTreeSet<ComponentDependency>>,
    manifest_tools: BTreeSet<String>,
    required_manifest_tools: BTreeSet<String>,
    manifest_components: BTreeSet<ComponentName>,
    middleware_inputs: Vec<MiddlewareInput>,
}

impl BridgeDependencyPlan {
    pub(crate) fn environment(&self) -> Option<&EnvironmentName> {
        self.environment.as_ref()
    }

    pub(super) fn action_count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn operation(
        &self,
        id: &BridgeDependencyId,
    ) -> anyhow::Result<&BridgeDependencyOperation> {
        self.entries
            .get(id)
            .map(|entry| &entry.operation)
            .ok_or_else(|| anyhow::anyhow!("Unchecked bridge dependency {id:?}"))
    }

    pub(super) fn plan<'a>(
        ctx: &BuildContext<'_>,
        stages: impl Iterator<Item = &'a BuildStage>,
    ) -> anyhow::Result<Self> {
        let app = ctx.application();
        let dependencies = stages
            .map(|stage| {
                (
                    stage.component.clone(),
                    app.component(&stage.component)
                        .properties()
                        .dependencies
                        .iter()
                        .cloned()
                        .collect::<BTreeSet<_>>(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut plan = Self {
            environment: Some(app.environment_name().clone()),
            dependencies,
            manifest_components: ctx.application_context().selected_component_names().clone(),
            ..Self::default()
        };
        if ctx.custom_bridge_sdk_target().is_none() {
            for (_, _, targets) in app.bridge_sdks().for_all_used_modes() {
                if let Some(tools) = &targets.tools {
                    let tools = tools.clone().into_set();
                    if !tools.contains("*") {
                        plan.required_manifest_tools.extend(tools.iter().cloned());
                    }
                    plan.manifest_tools.extend(tools);
                }
            }
        }
        let release_effects =
            BTreeSet::from([BuildEffect::RemoteRead, BuildEffect::ConditionalGrantUpsert]);
        for (name, reference) in app.remote_release_references() {
            plan.entries.insert(
                BridgeDependencyId::Tool(name.clone()),
                BridgeDependencyAction {
                    operation: BridgeDependencyOperation::ToolRelease(
                        reference
                            .to_release_reference()
                            .map_err(anyhow::Error::msg)?,
                    ),
                    effects: release_effects.clone(),
                },
            );
        }
        for (name, reference) in app.remote_tool_middleware_release_references() {
            plan.entries.insert(
                BridgeDependencyId::Middleware(name.clone()),
                BridgeDependencyAction {
                    operation: BridgeDependencyOperation::MiddlewareRelease(
                        reference
                            .to_release_reference()
                            .map_err(anyhow::Error::msg)?,
                    ),
                    effects: release_effects.clone(),
                },
            );
        }
        let scope = app.environment_tool_bridge_requests(
            &plan.dependencies.keys().cloned().collect(),
            ctx.custom_bridge_sdk_target().is_none(),
        );
        if scope.wildcard || !scope.names.is_empty() {
            plan.entries.insert(
                BridgeDependencyId::EnvironmentTools,
                BridgeDependencyAction {
                    operation: BridgeDependencyOperation::EnvironmentTools {
                        names: scope.names,
                        wildcard: scope.wildcard,
                        mcp_imports: app
                            .mcp_imports(app.environment_name())
                            .into_iter()
                            .flatten()
                            .enumerate()
                            .map(|(index, import)| (index, import.import.prefix.clone()))
                            .collect(),
                    },
                    effects: BTreeSet::from([
                        BuildEffect::RemoteRead,
                        BuildEffect::ResolveMcpImports,
                    ]),
                },
            );
        }
        for (tool, binding) in app.environment_tool_bindings()? {
            plan.add_binding(&tool, &binding)?;
        }
        Ok(plan)
    }

    fn add_binding(&mut self, tool: &str, binding: &ToolBindingState) -> anyhow::Result<()> {
        let middleware = binding
            .middleware_installations()
            .map_err(anyhow::Error::msg)?
            .unwrap_or_default()
            .into_iter()
            .map(|installation| installation.name)
            .filter(|name| {
                self.entries
                    .contains_key(&BridgeDependencyId::Middleware(name.clone()))
            })
            .collect();
        self.middleware_inputs.push(MiddlewareInput {
            tool: tool.into(),
            middleware,
        });
        Ok(())
    }

    pub fn environment_requests(&self) -> Option<EnvironmentToolBridgeRequests> {
        match &self
            .entries
            .get(&BridgeDependencyId::EnvironmentTools)?
            .operation
        {
            BridgeDependencyOperation::EnvironmentTools {
                names, wildcard, ..
            } => Some(EnvironmentToolBridgeRequests {
                names: names.clone(),
                wildcard: *wildcard,
            }),
            _ => unreachable!(),
        }
    }

    pub fn selected(
        &self,
        ctx: &ApplicationContext,
        components: &BTreeSet<ComponentName>,
        metadata: &BTreeMap<ComponentName, ExtractedComponentMetadata>,
        environment: Option<&ResolvedEnvironmentTools>,
        limits: BuildPlanLimits,
    ) -> anyhow::Result<BTreeSet<BridgeDependencyId>> {
        if self.environment.is_none() {
            return Ok(BTreeSet::new());
        }
        let mut selected = BTreeSet::new();
        let mut tools = BTreeSet::new();
        let mut environment_names = BTreeSet::new();
        for component in components {
            let dependencies = self.dependencies.get(component).ok_or_else(|| {
                anyhow::anyhow!("Unchecked bridge dependency consumer '{component}'")
            })?;
            for dependency in dependencies {
                if let ComponentDependency::Tool { source, tool_name } = dependency {
                    tools.insert(tool_name.to_string());
                    match source {
                        SubjectSource::RemoteRelease => {
                            selected.insert(BridgeDependencyId::Tool(tool_name.clone()));
                        }
                        SubjectSource::EnvironmentTool => {
                            selected.insert(BridgeDependencyId::EnvironmentTools);
                            environment_names.insert(tool_name.clone());
                        }
                        SubjectSource::Local { .. } => {}
                    }
                }
            }
        }
        for matcher in &self.manifest_tools {
            for id in self.entries.keys() {
                if let BridgeDependencyId::Tool(name) = id
                    && (matcher == "*" || matcher == name.as_str())
                {
                    selected.insert(id.clone());
                    tools.insert(name.to_string());
                }
            }
        }
        if !self.manifest_tools.is_empty() {
            for component in &self.manifest_components {
                let Some(metadata) = metadata.get(component) else {
                    continue;
                };
                for name in component_tool_declarations(
                    ctx.application(),
                    component,
                    &metadata.tools,
                    ctx.installed_component(component).is_some(),
                )
                .into_keys()
                {
                    if self.manifest_tools.contains("*")
                        || self.manifest_tools.contains(component.as_str())
                        || self.manifest_tools.contains(name.as_str())
                    {
                        tools.insert(name.to_string());
                    }
                }
            }
        }
        if let Some(scope) = self.environment_requests() {
            for matcher in &self.manifest_tools {
                if matcher != "*" && !scope.names.contains(matcher) {
                    continue;
                }
                selected.insert(BridgeDependencyId::EnvironmentTools);
                if matcher == "*" {
                    continue;
                }
                if let Some(environment) = environment
                    && self.required_manifest_tools.contains(matcher)
                    && !tools.contains(matcher)
                    && self
                        .manifest_components
                        .iter()
                        .all(|name| metadata.contains_key(name))
                {
                    let name = ToolName::try_from(matcher.as_str()).map_err(anyhow::Error::msg)?;
                    environment.tool(&name)?;
                }
                tools.insert(matcher.clone());
            }
        }
        if selected.contains(&BridgeDependencyId::EnvironmentTools)
            && let Some(environment) = environment
        {
            self.validate_environment_result(environment, limits)?;
            for name in &environment_names {
                environment.tool(name)?;
            }
            if self.manifest_tools.contains("*") {
                tools.extend(
                    environment
                        .ambient_tools
                        .iter()
                        .map(|tool| tool.name.to_string()),
                );
                tools.extend(
                    environment
                        .mcp_tools
                        .iter()
                        .filter_map(|tool| tool.definition.name().map(str::to_string)),
                );
            }
        }
        ensure!(
            tools.len() <= limits.edges,
            "Bridge dependency result limit exceeded"
        );
        for input in &self.middleware_inputs {
            if !tools.contains(&input.tool) {
                continue;
            }
            selected.extend(
                input
                    .middleware
                    .iter()
                    .cloned()
                    .map(BridgeDependencyId::Middleware),
            );
        }
        self.validate_selection(&selected, limits)?;
        Ok(selected)
    }

    pub fn validate_selection(
        &self,
        selected: &BTreeSet<BridgeDependencyId>,
        limits: BuildPlanLimits,
    ) -> anyhow::Result<()> {
        ensure!(
            selected.len() <= limits.actions,
            "Bridge dependency action limit exceeded"
        );
        for id in selected {
            ensure!(
                self.entries.contains_key(id),
                "Unchecked bridge dependency {id:?}"
            );
        }
        Ok(())
    }

    pub fn validate_environment_result(
        &self,
        result: &ResolvedEnvironmentTools,
        limits: BuildPlanLimits,
    ) -> anyhow::Result<()> {
        let Some(BridgeDependencyAction {
            operation: BridgeDependencyOperation::EnvironmentTools { mcp_imports, .. },
            ..
        }) = self.entries.get(&BridgeDependencyId::EnvironmentTools)
        else {
            anyhow::bail!("Unchecked environment tool resolver");
        };
        ensure!(
            result.result_count() <= limits.edges,
            "Bridge dependency result limit exceeded"
        );
        for (index, name, upstream) in result
            .mcp_tools
            .iter()
            .map(|tool| {
                (
                    tool.import_index,
                    tool.definition.name(),
                    tool.upstream_name.as_str(),
                )
            })
            .chain(result.mcp_diagnostics.iter().map(|diagnostic| {
                (
                    diagnostic.import_index,
                    Some(diagnostic.canonical_name.as_str()),
                    diagnostic.upstream_name.as_str(),
                )
            }))
        {
            let (_, prefix) = mcp_imports
                .iter()
                .find(|(candidate, _)| *candidate == index as usize)
                .ok_or_else(|| anyhow::anyhow!("Unchecked MCP import result {index}"))?;
            let sanitized = golem_mcp_import::tool::sanitize_name(upstream);
            let expected = prefix
                .as_ref()
                .map(|prefix| format!("{prefix}-{sanitized}"))
                .unwrap_or(sanitized);
            ensure!(
                name == Some(expected.as_str()),
                "MCP result is outside its checked import scope: {name:?}"
            );
        }
        Ok(())
    }

    pub(super) fn edge_count(&self) -> usize {
        self.dependencies.values().map(BTreeSet::len).sum::<usize>()
            + self.manifest_tools.len()
            + self.manifest_components.len()
            + self
                .middleware_inputs
                .iter()
                .map(|input| 1 + input.middleware.len())
                .sum::<usize>()
            + self
                .environment_requests()
                .map_or(0, |scope| scope.names.len())
            + self
                .entries
                .values()
                .map(|entry| match &entry.operation {
                    BridgeDependencyOperation::EnvironmentTools { mcp_imports, .. } => {
                        mcp_imports.len()
                    }
                    _ => 0,
                })
                .sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::ApplicationContext;
    use crate::model::app::{
        Application, ApplicationPreload, BuildConfig, ComponentPresetSelector,
    };
    use crate::model::app_raw;
    use test_r::test;

    fn inventory(bridges: &str) -> (BridgeDependencyPlan, ApplicationContext, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("golem.yaml");
        std::fs::write(
            &manifest,
            format!(
                "{}\n{bridges}",
                r#"
manifestVersion: 2.0.0
app: bridge-dependency-inputs
environments:
  local:
    server: local
components:
  app:early:
    componentWasm: early.wasm
    dependencies:
      tools: [search]
  app:late:
    componentWasm: late.wasm
    dependencies:
      tools: [native-echo, acme-search-files]
tools:
  search:
    release:
      releaseId: 00000000-0000-0000-0000-000000000001
    middleware: [audit, owner-audit]
  middleware:
    audit:
      release:
        releaseId: 00000000-0000-0000-0000-000000000002
    owner-audit:
      release:
        releaseId: 00000000-0000-0000-0000-000000000003
mcp:
  imports:
    local:
      - url: https://tools.example/mcp
        prefix: acme
"#
            ),
        )
        .unwrap();
        let raw = vec![app_raw::ApplicationWithSource::from_yaml_file(&manifest).unwrap()];
        let (preload, _, errors) = Application::preload_from_raw_apps(&raw).into_product();
        assert!(errors.is_empty(), "{errors:?}");
        let ApplicationPreload {
            application_name,
            environments,
            local_server,
            ..
        } = preload.unwrap();
        let (app, _, errors) = Application::from_raw_apps(
            directory.path().to_owned(),
            application_name,
            environments,
            local_server,
            ComponentPresetSelector {
                environment: "local".parse().unwrap(),
                presets: vec![],
            },
            raw,
        )
        .into_product();
        assert!(errors.is_empty(), "{errors:?}");
        let ctx = ApplicationContext::for_test(app.unwrap());
        let stages = ctx
            .application()
            .component_names()
            .map(|name| BuildStage {
                component: name.clone(),
                dependencies: BTreeSet::new(),
                inputs: BTreeSet::new(),
                actions: vec![],
            })
            .collect::<Vec<_>>();
        let plan = BridgeDependencyPlan::plan(
            &BuildContext::new(
                &ctx,
                &BuildConfig::default(),
                &crate::app::build::BuildExecution::default(),
            ),
            stages.iter(),
        )
        .unwrap();
        (plan, ctx, directory)
    }

    #[test]
    fn bridge_dependency_inputs_select_fixed_releases_and_late_environment_scope() {
        let (mut plan, ctx, _directory) = inventory("");
        let limits = BuildPlanLimits::default();
        let early = ComponentName("app:early".into());
        let remote = BridgeDependencyId::Tool("search".try_into().unwrap());
        let audit = BridgeDependencyId::Middleware("audit".try_into().unwrap());
        let owner_audit = BridgeDependencyId::Middleware("owner-audit".try_into().unwrap());
        assert_eq!(plan.action_count(), 4);
        assert_eq!(plan.environment().unwrap().0, "local");
        assert!(matches!(
            plan.operation(&remote).unwrap(),
            BridgeDependencyOperation::ToolRelease(_)
        ));
        assert_eq!(
            plan.selected(
                &ctx,
                &BTreeSet::from([early.clone()]),
                &BTreeMap::new(),
                None,
                limits
            )
            .unwrap(),
            BTreeSet::from([remote.clone(), audit.clone(), owner_audit.clone()])
        );
        let metadata = BTreeMap::from([(
            early.clone(),
            ExtractedComponentMetadata {
                agent_types: vec![],
                tools: vec![],
                tool_middlewares: vec![],
                oplog_processor_config: None,
            },
        )]);
        assert_eq!(
            plan.selected(
                &ctx,
                &BTreeSet::from([early.clone()]),
                &metadata,
                None,
                limits
            )
            .unwrap(),
            BTreeSet::from([remote.clone(), audit.clone(), owner_audit.clone()])
        );
        assert_eq!(
            plan.selected(
                &ctx,
                &BTreeSet::from([early, ComponentName("app:late".into())]),
                &metadata,
                None,
                limits
            )
            .unwrap(),
            BTreeSet::from([
                remote.clone(),
                audit,
                owner_audit,
                BridgeDependencyId::EnvironmentTools
            ])
        );
        let requests = plan.environment_requests().unwrap();
        assert!(!requests.wildcard);
        assert_eq!(
            requests.names,
            BTreeSet::from(["native-echo".into(), "acme-search-files".into()])
        );
        assert!(
            plan.entries[&remote]
                .effects
                .contains(&BuildEffect::ConditionalGrantUpsert)
        );
        assert_eq!(
            plan.entries[&BridgeDependencyId::EnvironmentTools].effects,
            BTreeSet::from([BuildEffect::RemoteRead, BuildEffect::ResolveMcpImports])
        );
        let definition = |name: &str| golem_common::schema::tool::Tool {
            version: "1.0.0".into(),
            requires_filesystem: false,
            http_mount: None,
            commands: golem_common::schema::tool::CommandTree {
                nodes: vec![golem_common::schema::tool::CommandNode {
                    name: name.into(),
                    aliases: vec![],
                    doc: Default::default(),
                    http: None,
                    globals: Default::default(),
                    subcommands: vec![],
                    body: None,
                }],
            },
            schema: golem_common::schema::SchemaGraph::empty(),
        };
        let mut result = ResolvedEnvironmentTools {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            ambient_tools: vec![
                golem_common::model::deployment::DeploymentPlanAmbientToolEntry {
                    release_id: golem_common::model::tool_release::ToolReleaseId::new(),
                    name: "native-echo".try_into().unwrap(),
                    version: golem_common::model::deployment::ToolVersion("1.0.0".into()),
                    source_digest: Default::default(),
                    owner_account_id: golem_common::model::account::AccountId::new(),
                    owner_account_email: golem_common::model::account::AccountEmail::new(
                        "native@example.com",
                    ),
                    metadata_version: golem_common::model::deployment::ToolMetadataVersion(
                        "1.0.0".into(),
                    ),
                    metadata_digest: Default::default(),
                    definition: definition("native-echo"),
                    provision: Default::default(),
                    environment_binding: Default::default(),
                },
            ],
            mcp_tools: vec![golem_client::model::McpResolvedTool {
                import_index: 0,
                upstream_name: "Search Files".into(),
                digest: "projection".into(),
                definition: definition("acme-search-files"),
            }],
            mcp_diagnostics: vec![],
        };
        let late = BTreeSet::from([ComponentName("app:late".into())]);
        assert_eq!(
            plan.selected(&ctx, &late, &metadata, Some(&result), limits)
                .unwrap(),
            BTreeSet::from([BridgeDependencyId::EnvironmentTools])
        );
        plan.manifest_tools = BTreeSet::from(["native-echo".into(), "acme-search-files".into()]);
        plan.required_manifest_tools = plan.manifest_tools.clone();
        plan.manifest_components.clear();
        assert_eq!(
            plan.selected(
                &ctx,
                &BTreeSet::new(),
                &BTreeMap::new(),
                Some(&result),
                limits
            )
            .unwrap(),
            BTreeSet::from([BridgeDependencyId::EnvironmentTools])
        );
        let fixed_edges = plan.edge_count();
        let bounded = super::super::BuildPlan::new(
            vec![],
            BuildPlanLimits {
                edges: fixed_edges + 2,
                ..limits
            },
        )
        .unwrap()
        .with_bridge_dependencies(plan.clone())
        .unwrap();
        plan.validate_environment_result(&result, bounded.bridge_dependency_limits())
            .unwrap();
        assert!(
            plan.validate_environment_result(
                &result,
                BuildPlanLimits {
                    edges: bounded.bridge_dependency_limits().edges - 1,
                    ..limits
                }
            )
            .is_err()
        );
        result.mcp_tools[0].import_index = 1;
        assert!(
            plan.selected(&ctx, &late, &metadata, Some(&result), limits)
                .unwrap_err()
                .to_string()
                .contains("Unchecked MCP import result")
        );
        result.mcp_tools[0].import_index = 0;
        result.mcp_tools[0].upstream_name = "Different Tool".into();
        assert!(
            plan.selected(&ctx, &late, &metadata, Some(&result), limits)
                .unwrap_err()
                .to_string()
                .contains("outside its checked import scope")
        );
        let component = ComponentName("app:late".into());
        plan.dependencies.insert(component.clone(), BTreeSet::new());
        plan.manifest_components.insert(component.clone());
        plan.manifest_tools = BTreeSet::from(["native-echo".into()]);
        plan.required_manifest_tools = plan.manifest_tools.clone();
        let mut metadata = BTreeMap::from([(
            component.clone(),
            ExtractedComponentMetadata {
                tools: vec![definition("native-echo")],
                agent_types: vec![],
                tool_middlewares: vec![],
                oplog_processor_config: None,
            },
        )]);
        result.ambient_tools.clear();
        result.mcp_tools.clear();
        assert_eq!(
            plan.selected(&ctx, &late, &metadata, Some(&result), limits)
                .unwrap(),
            BTreeSet::from([BridgeDependencyId::EnvironmentTools])
        );
        metadata.get_mut(&component).unwrap().tools.clear();
        assert!(
            plan.selected(&ctx, &late, &metadata, Some(&result), limits)
                .unwrap_err()
                .to_string()
                .contains("Environment tool dependency 'native-echo' was not found")
        );
        metadata.clear();
        assert_eq!(
            plan.selected(&ctx, &late, &metadata, Some(&result), limits)
                .unwrap(),
            BTreeSet::from([BridgeDependencyId::EnvironmentTools])
        );
        plan.manifest_components.clear();
        assert!(
            plan.selected(&ctx, &late, &metadata, Some(&result), limits)
                .unwrap_err()
                .to_string()
                .contains("Environment tool dependency 'native-echo' was not found")
        );
    }

    #[test]
    fn wildcard_only_supersedes_explicit_matchers_in_the_same_bridge_request() {
        for (bridges, valid) in [
            (
                "bridge:\n  rust:\n    internal:\n      tools: ['*', missing]\n",
                true,
            ),
            (
                "bridge:\n  rust:\n    internal:\n      tools: ['*', missing]\n  ts:\n    internal:\n      tools: [missing]\n",
                false,
            ),
        ] {
            let (mut plan, ctx, _directory) = inventory(bridges);
            plan.manifest_components.clear();
            let environment = ResolvedEnvironmentTools {
                environment_id: golem_common::model::environment::EnvironmentId::new(),
                ambient_tools: vec![],
                mcp_tools: vec![],
                mcp_diagnostics: vec![],
            };
            let result = plan.selected(
                &ctx,
                &BTreeSet::new(),
                &BTreeMap::new(),
                Some(&environment),
                BuildPlanLimits::default(),
            );
            if valid {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("'missing' was not found")
                );
            }
        }
    }

    #[test]
    fn bridge_dependencies_refuse_unknown_inputs_and_check_both_sides_of_bounds() {
        let (plan, ctx, _directory) = inventory("");
        let remote = BridgeDependencyId::Tool("search".try_into().unwrap());
        let selected = BTreeSet::from([remote]);
        let mut limits = BuildPlanLimits {
            components: 2,
            actions: 1,
            edges: 2,
        };
        plan.validate_selection(&selected, limits).unwrap();
        limits.actions = 0;
        assert!(
            plan.validate_selection(&selected, limits)
                .unwrap_err()
                .to_string()
                .contains("action limit")
        );
        assert!(
            plan.validate_selection(
                &BTreeSet::from([BridgeDependencyId::Tool("undeclared".try_into().unwrap())]),
                BuildPlanLimits::default()
            )
            .unwrap_err()
            .to_string()
            .contains("Unchecked bridge dependency")
        );
        assert!(
            plan.operation(&BridgeDependencyId::Tool("undeclared".try_into().unwrap()))
                .unwrap_err()
                .to_string()
                .contains("Unchecked bridge dependency")
        );
        assert!(
            plan.selected(
                &ctx,
                &BTreeSet::from([ComponentName("app:outside".into())]),
                &BTreeMap::new(),
                None,
                BuildPlanLimits::default()
            )
            .unwrap_err()
            .to_string()
            .contains("Unchecked bridge dependency consumer")
        );
        let mut result = ResolvedEnvironmentTools {
            environment_id: golem_common::model::environment::EnvironmentId::new(),
            ambient_tools: vec![],
            mcp_tools: vec![],
            mcp_diagnostics: vec![],
        };
        for index in 0..2 {
            result
                .mcp_diagnostics
                .push(crate::app::context::ResolvedMcpDiagnostic {
                    canonical_name: format!("acme-rejected-{index}"),
                    import_index: 0,
                    upstream_name: format!("rejected-{index}"),
                    reason: "unsupported schema".into(),
                });
        }
        plan.validate_environment_result(&result, limits).unwrap();
        limits.edges = 1;
        assert!(
            plan.validate_environment_result(&result, limits)
                .unwrap_err()
                .to_string()
                .contains("result limit")
        );
        assert!(
            plan.selected(
                &ctx,
                &BTreeSet::from([ComponentName("app:late".into())]),
                &BTreeMap::new(),
                Some(&ResolvedEnvironmentTools {
                    mcp_diagnostics: vec![],
                    ..result
                }),
                BuildPlanLimits::default()
            )
            .unwrap_err()
            .to_string()
            .contains("Environment tool dependency 'acme-search-files'")
        );
    }
}

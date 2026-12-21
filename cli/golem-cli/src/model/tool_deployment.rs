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

use crate::model::app::WithSource;
use crate::model::app_raw::ToolDeclaration;
use crate::model::cli_output::StructuredOutput;
use crate::model::text_format::{Column, TextOutput, log_table, new_table_full_condensed};
use crate::validation::ValidationBuilder;
use golem_common::model::component::ComponentName;
use golem_common::model::environment_tool_grant::EnvironmentToolGrantWithDetails;
use golem_common::model::tool::{DeployedRegisteredTool, ToolName};
use golem_common::schema::tool::Tool;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployedToolView {
    pub tool: DeployedRegisteredTool,
}

impl StructuredOutput for DeployedToolView {
    const KIND: &'static str = "tool.get";
}

impl TextOutput for DeployedToolView {
    fn log(&self) {
        log_deployed_tools(std::slice::from_ref(&self.tool));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployedToolListView {
    pub tools: Vec<DeployedRegisteredTool>,
}

impl StructuredOutput for DeployedToolListView {
    const KIND: &'static str = "tool.list";
}

impl TextOutput for DeployedToolListView {
    fn log(&self) {
        log_deployed_tools(&self.tools);
    }
}

fn log_deployed_tools(tools: &[DeployedRegisteredTool]) {
    let mut table = new_table_full_condensed(vec![
        Column::new("Tool"),
        Column::new("Release ID"),
        Column::new("Owner"),
        Column::new("Deployment Revision"),
        Column::new("Metadata Version"),
    ]);
    for tool in tools {
        table.add_row(vec![
            tool.name.to_string(),
            tool.release_id.map(|id| id.to_string()).unwrap_or_default(),
            tool.owner_account_email.to_string(),
            tool.deployment_revision.to_string(),
            tool.metadata_version.clone(),
        ]);
    }
    log_table(table);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolValidationPhase {
    StructuralMetadata,
    DeclarationDiscoveryIdentity,
    BindingReferences,
    LocalResolution,
    BindingSemantics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolValidationSeverity {
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolValidationCode {
    InvalidDeclaration,
    InvalidName,
    ReservedMiddleware,
    DuplicateDeclaration,
    InvalidDefinition,
    DuplicateImplementation,
    MissingDeclaration,
    MissingImplementation,
    UnusedDeclaration,
    ReleaseNotGranted,
    UnknownToolReference,
    UnknownAgentReference,
    VersionMismatch,
    AccountMismatch,
    InvalidParameters,
    InvalidProvision,
    InvalidConfigScope,
    InvalidSecretScope,
    RevealableScopeNarrowed,
    ScopeOutsideEnvironment,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolEntityPath {
    pub entity_kind: String,
    pub entity_name: String,
    pub field_path: String,
}

impl ToolEntityPath {
    pub fn tool(tool_name: impl ToString, field_path: impl Into<String>) -> Self {
        Self {
            entity_kind: "tool".to_string(),
            entity_name: tool_name.to_string(),
            field_path: field_path.into(),
        }
    }

    pub fn agent(agent_name: impl ToString, field_path: impl Into<String>) -> Self {
        Self {
            entity_kind: "agent".to_string(),
            entity_name: agent_name.to_string(),
            field_path: field_path.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolValidationIssue {
    pub phase: ToolValidationPhase,
    pub severity: ToolValidationSeverity,
    pub path: ToolEntityPath,
    pub source: Option<PathBuf>,
    pub code: ToolValidationCode,
    pub message: String,
}

impl Ord for ToolValidationIssue {
    fn cmp(&self, other: &Self) -> Ordering {
        (
            self.phase,
            &self.path.entity_kind,
            &self.path.entity_name,
            &self.source,
            &self.path.field_path,
            self.code,
            self.severity,
            &self.message,
        )
            .cmp(&(
                other.phase,
                &other.path.entity_kind,
                &other.path.entity_name,
                &other.source,
                &other.path.field_path,
                other.code,
                other.severity,
                &other.message,
            ))
    }
}

impl PartialOrd for ToolValidationIssue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl ToolValidationIssue {
    pub fn error(
        phase: ToolValidationPhase,
        code: ToolValidationCode,
        path: ToolEntityPath,
        source: Option<PathBuf>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            phase,
            severity: ToolValidationSeverity::Error,
            path,
            source,
            code,
            message: message.into(),
        }
    }

    pub fn warning(
        phase: ToolValidationPhase,
        code: ToolValidationCode,
        path: ToolEntityPath,
        source: Option<PathBuf>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            phase,
            severity: ToolValidationSeverity::Warning,
            path,
            source,
            code,
            message: message.into(),
        }
    }

    pub fn render(&self) -> String {
        format!("[{:?}/{:?}] {}", self.phase, self.code, self.message)
    }
}

pub fn add_tool_issues(
    validation: &mut ValidationBuilder,
    issues: impl IntoIterator<Item = ToolValidationIssue>,
) {
    let mut issues = issues.into_iter().collect::<Vec<_>>();
    issues.sort();
    for issue in issues {
        let mut context = vec![
            (
                "entity",
                format!("{} {}", issue.path.entity_kind, issue.path.entity_name),
            ),
            ("field", issue.path.field_path.clone()),
        ];
        if let Some(source) = &issue.source {
            context.insert(0, ("source", source.display().to_string()));
        }
        validation.with_context(context, |validation| match issue.severity {
            ToolValidationSeverity::Warning => validation.add_warn(issue.render()),
            ToolValidationSeverity::Error => validation.add_error(issue.render()),
        });
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ToolImplementationSource {
    Component {
        component_name: ComponentName,
    },
    RemoteRelease {
        grant: Box<EnvironmentToolGrantWithDetails>,
    },
}

impl ToolImplementationSource {
    pub fn local_component_name(&self) -> Option<&ComponentName> {
        match self {
            Self::Component { component_name } => Some(component_name),
            Self::RemoteRelease { .. } => None,
        }
    }

    pub fn release_grant(&self) -> Option<&EnvironmentToolGrantWithDetails> {
        match self {
            Self::Component { .. } => None,
            Self::RemoteRelease { grant } => Some(grant),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveredToolImplementation {
    pub definition: Tool,
    pub implementation: ToolImplementationSource,
    pub diagnostic_source: Option<PathBuf>,
}

/// Resolves declaration names independently of the tool names exported by components.
/// Package tools require the installer's explicit declarations; ordinary application tools
/// also have same-name implicit declarations.
pub fn resolve_local_tool_declarations(
    declarations: &mut BTreeMap<ToolName, WithSource<ToolDeclaration>>,
    implementations: BTreeMap<ToolName, Vec<DiscoveredToolImplementation>>,
    package_components: &BTreeSet<ComponentName>,
) -> BTreeMap<ToolName, Vec<DiscoveredToolImplementation>> {
    let mut implicit_names = BTreeSet::new();
    for (name, sources) in &implementations {
        let application_source = sources.iter().find(|source| {
            source
                .implementation
                .local_component_name()
                .is_some_and(|component| !package_components.contains(component))
        });
        if let Some(source) = application_source
            && !declarations.contains_key(name)
        {
            implicit_names.insert(name.clone());
            declarations.entry(name.clone()).or_insert_with(|| {
                WithSource::new(
                    source.diagnostic_source.clone().unwrap_or_default(),
                    ToolDeclaration::default(),
                )
            });
        }
    }

    declarations
        .iter()
        .filter(|(_, declaration)| declaration.value.release.is_none())
        .filter_map(|(name, declaration)| {
            let guest_name = declaration.value.tool.as_ref().unwrap_or(name);
            let sources = implementations
                .get(guest_name)?
                .iter()
                .filter(|source| {
                    let component = source.implementation.local_component_name();
                    (!implicit_names.contains(name)
                        || component
                            .is_some_and(|component| !package_components.contains(component)))
                        && declaration
                            .value
                            .component
                            .as_ref()
                            .is_none_or(|selected| component == Some(selected))
                })
                .cloned()
                .collect::<Vec<_>>();
            (!sources.is_empty()).then(|| (name.clone(), sources))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        DiscoveredToolImplementation, ToolEntityPath, ToolImplementationSource, ToolValidationCode,
        ToolValidationIssue, ToolValidationPhase, resolve_local_tool_declarations,
    };
    use crate::model::app::WithSource;
    use crate::model::app_raw::ToolDeclaration;
    use golem_common::model::component::ComponentName;
    use golem_common::model::tool::ToolName;
    use golem_common::schema::SchemaGraph;
    use golem_common::schema::tool::{CommandNode, CommandTree, Tool};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use test_r::test;

    fn implementation(component: &str, tool: &str) -> DiscoveredToolImplementation {
        DiscoveredToolImplementation {
            definition: Tool {
                version: "1.0.0".into(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree {
                    nodes: vec![CommandNode {
                        name: tool.into(),
                        aliases: vec![],
                        doc: Default::default(),
                        http: None,
                        globals: Default::default(),
                        subcommands: vec![],
                        body: None,
                    }],
                },
                schema: SchemaGraph::empty(),
            },
            implementation: ToolImplementationSource::Component {
                component_name: ComponentName(component.into()),
            },
            diagnostic_source: Some(PathBuf::from("golem.yaml")),
        }
    }

    #[test]
    fn local_declarations_keep_guest_selection_and_implicit_tools_separate() {
        let name = |name: &str| ToolName::try_from(name).unwrap();
        let mut declarations = BTreeMap::from([
            (
                name("report-west"),
                WithSource::new(
                    PathBuf::from("golem.yaml"),
                    ToolDeclaration {
                        component: Some(ComponentName("example:provider".into())),
                        tool: Some(name("report")),
                        config: Some(serde_json::json!({"region": "west"})),
                        ..Default::default()
                    },
                ),
            ),
            (
                name("report"),
                WithSource::new(
                    PathBuf::from("golem.yaml"),
                    ToolDeclaration {
                        component: Some(ComponentName("example:provider".into())),
                        config: Some(serde_json::json!({"region": "east"})),
                        ..Default::default()
                    },
                ),
            ),
            (
                name("wrong-name"),
                WithSource::new(
                    PathBuf::from("golem.yaml"),
                    ToolDeclaration {
                        component: Some(ComponentName("example:provider".into())),
                        ..Default::default()
                    },
                ),
            ),
        ]);
        let resolved = resolve_local_tool_declarations(
            &mut declarations,
            BTreeMap::from([
                (
                    name("report"),
                    vec![
                        implementation("example:other", "report"),
                        implementation("example:provider", "report"),
                    ],
                ),
                (
                    name("audit"),
                    vec![implementation("example:provider", "audit")],
                ),
                (name("grep"), vec![implementation("installed:grep", "grep")]),
            ]),
            &BTreeSet::from([ComponentName("installed:grep".into())]),
        );
        assert_eq!(
            resolved.keys().map(ToolName::as_str).collect::<Vec<_>>(),
            ["audit", "report", "report-west"]
        );
        assert_eq!(
            resolved[&name("report-west")][0].definition.name(),
            Some("report")
        );
        for tool in ["report", "report-west"] {
            assert_eq!(resolved[&name(tool)].len(), 1);
            assert_eq!(
                resolved[&name(tool)][0]
                    .implementation
                    .local_component_name(),
                Some(&ComponentName("example:provider".into()))
            );
        }
        assert_eq!(
            declarations[&name("report")].value.config,
            Some(serde_json::json!({"region": "east"}))
        );
        assert_eq!(
            declarations[&name("report-west")].value.config,
            Some(serde_json::json!({"region": "west"}))
        );
        assert!(!declarations.contains_key(&name("grep")));
        assert!(!resolved.contains_key(&name("wrong-name")));
    }

    #[test]
    fn implicit_application_tool_does_not_select_an_undeclared_package_tool() {
        let name = ToolName::try_from("report").unwrap();
        let mut declarations = BTreeMap::new();
        let resolved = resolve_local_tool_declarations(
            &mut declarations,
            BTreeMap::from([(
                name.clone(),
                vec![
                    implementation("installed:provider", "report"),
                    implementation("example:provider", "report"),
                ],
            )]),
            &BTreeSet::from([ComponentName("installed:provider".into())]),
        );
        assert_eq!(resolved[&name].len(), 1);
        assert_eq!(
            resolved[&name][0].implementation.local_component_name(),
            Some(&ComponentName("example:provider".into()))
        );
    }

    #[test]
    fn validation_issue_order_uses_source_before_field_path() {
        let mut issues = [
            ToolValidationIssue::error(
                ToolValidationPhase::BindingReferences,
                ToolValidationCode::UnknownToolReference,
                ToolEntityPath::tool("grep", "a.field"),
                Some(PathBuf::from("z.yaml")),
                "z",
            ),
            ToolValidationIssue::error(
                ToolValidationPhase::BindingReferences,
                ToolValidationCode::UnknownToolReference,
                ToolEntityPath::tool("grep", "z.field"),
                Some(PathBuf::from("a.yaml")),
                "a",
            ),
        ];

        issues.sort();

        assert_eq!(issues[0].source, Some(PathBuf::from("a.yaml")));
        assert_eq!(issues[1].source, Some(PathBuf::from("z.yaml")));
    }
}

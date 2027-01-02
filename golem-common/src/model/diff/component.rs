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

use crate::model::component::ComponentPackageMetadata;
use crate::model::component_metadata::OplogProcessorConfigDeclaration;
use crate::model::diff::DiffError;
use crate::model::diff::agent::AgentTypeProvisionConfig;
use crate::model::diff::hash::{Hash, HashOf, Hashable, hash_from_serialized_value};
use crate::model::diff::plugin::PluginInstallation;
use crate::model::diff::ser::serialize_with_mode;
use crate::model::diff::{BTreeMapDiff, Diffable};
use crate::model::json::NormalizedJsonValue;
use crate::model::tool::ToolBindingInput;
use crate::schema::AgentTypeSchema;
use crate::schema::tool::{Tool, ToolMiddleware};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Top-level diffable component state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Component {
    pub wasm_hash: Hash,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_metadata: Option<ComponentPackageMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oplog_processor_config: Option<OplogProcessorConfigDeclaration>,
    /// Agent type declarations by agent type name. The registry stores the declarations
    /// that the component update sends, so they are not derived from `wasm_hash`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(serialize_with = "serialize_with_mode")]
    pub agent_types: BTreeMap<String, HashOf<AgentTypeSchema>>,
    #[serde(serialize_with = "serialize_with_mode")]
    pub component_config: HashOf<ComponentConfig>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(serialize_with = "serialize_with_mode")]
    pub agent_type_provision_configs: BTreeMap<String, HashOf<AgentTypeProvisionConfig>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(serialize_with = "serialize_with_mode")]
    pub tool_deployment_configs: BTreeMap<String, HashOf<ToolDeploymentConfig>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(serialize_with = "serialize_with_mode")]
    pub tool_middleware_deployment_configs:
        BTreeMap<String, HashOf<ToolMiddlewareDeploymentConfig>>,
}

/// Top-level component diff result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentDiff {
    pub wasm_changed: bool,
    pub package_metadata_changed: bool,
    pub oplog_processor_config_changed: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_type_changes: BTreeMapDiff<String, HashOf<AgentTypeSchema>>,
    pub component_config_changed: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_type_provision_config_changes: BTreeMapDiff<String, HashOf<AgentTypeProvisionConfig>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_deployment_config_changes: BTreeMapDiff<String, HashOf<ToolDeploymentConfig>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_middleware_deployment_config_changes:
        BTreeMapDiff<String, HashOf<ToolMiddlewareDeploymentConfig>>,
}

impl Diffable for Component {
    type DiffResult = ComponentDiff;

    fn diff(new: &Self, current: &Self) -> Result<Option<Self::DiffResult>, DiffError> {
        let wasm_changed = new.wasm_hash != current.wasm_hash;
        let package_metadata_changed = new.package_metadata != current.package_metadata;
        let oplog_processor_config_changed =
            new.oplog_processor_config != current.oplog_processor_config;
        let agent_type_changes = new
            .agent_types
            .diff_with_current(&current.agent_types)?
            .unwrap_or_default();
        let component_config_changed = !new.component_config.equals(&current.component_config)?;
        let agent_type_provision_config_changes = new
            .agent_type_provision_configs
            .diff_with_current(&current.agent_type_provision_configs)?
            .unwrap_or_default();
        let tool_deployment_config_changes = new
            .tool_deployment_configs
            .diff_with_current(&current.tool_deployment_configs)?
            .unwrap_or_default();
        let tool_middleware_deployment_config_changes = new
            .tool_middleware_deployment_configs
            .diff_with_current(&current.tool_middleware_deployment_configs)?
            .unwrap_or_default();

        Ok(
            if wasm_changed
                || package_metadata_changed
                || oplog_processor_config_changed
                || !agent_type_changes.is_empty()
                || component_config_changed
                || !agent_type_provision_config_changes.is_empty()
                || !tool_deployment_config_changes.is_empty()
                || !tool_middleware_deployment_config_changes.is_empty()
            {
                Some(ComponentDiff {
                    wasm_changed,
                    package_metadata_changed,
                    oplog_processor_config_changed,
                    agent_type_changes,
                    component_config_changed,
                    agent_type_provision_config_changes,
                    tool_deployment_config_changes,
                    tool_middleware_deployment_config_changes,
                })
            } else {
                None
            },
        )
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentConfig {
    pub initial_permissions: crate::model::diff::agent::AgentTypeInitialPermission,
    pub env: BTreeMap<String, String>,
    #[serde(serialize_with = "serialize_with_mode")]
    pub files_by_path: BTreeMap<String, HashOf<crate::model::diff::AgentFile>>,
    pub plugins_by_installation_name: BTreeMap<String, PluginInstallation>,
}

impl Hashable for ComponentConfig {
    fn hash(&self) -> Result<Hash, DiffError> {
        hash_from_serialized_value(self)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolMiddlewareDeploymentConfig {
    pub definition: ToolMiddleware,
    pub config: NormalizedJsonValue,
    pub env: BTreeMap<String, String>,
    #[serde(serialize_with = "serialize_with_mode")]
    pub files_by_path: BTreeMap<String, HashOf<crate::model::diff::AgentFile>>,
    pub plugins_by_installation_name: BTreeMap<String, PluginInstallation>,
}

impl Hashable for ToolMiddlewareDeploymentConfig {
    fn hash(&self) -> Result<Hash, DiffError> {
        hash_from_serialized_value(self)
    }
}

impl Hashable for AgentTypeSchema {
    fn hash(&self) -> Result<Hash, DiffError> {
        hash_from_serialized_value(self)
    }
}

impl Diffable for AgentTypeSchema {
    type DiffResult = AgentTypeSchema;

    fn diff(new: &Self, current: &Self) -> Result<Option<Self::DiffResult>, DiffError> {
        Ok((new.hash()? != current.hash()?).then(|| new.clone()))
    }
}

impl Diffable for ToolMiddlewareDeploymentConfig {
    type DiffResult = ToolMiddlewareDeploymentConfig;

    fn diff(new: &Self, current: &Self) -> Result<Option<Self::DiffResult>, DiffError> {
        Ok((new.hash()? != current.hash()?).then(|| new.clone()))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDeploymentConfig {
    pub definition: Tool,
    pub tool: crate::model::tool::ToolName,
    pub initial_permissions: crate::model::component::AgentTypeInitialPermissions,
    pub config: NormalizedJsonValue,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(serialize_with = "serialize_with_mode")]
    pub files_by_path: BTreeMap<String, HashOf<crate::model::diff::AgentFile>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins_by_installation_name: BTreeMap<String, PluginInstallation>,
    pub binding: ToolBindingInput,
    pub components: BTreeSet<crate::model::component::ComponentName>,
    pub agents: BTreeSet<crate::model::agent::AgentTypeName>,
}

impl Hashable for ToolDeploymentConfig {
    fn hash(&self) -> Result<Hash, DiffError> {
        hash_from_serialized_value(self)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDeploymentConfigDiff {
    pub definition_changed: bool,
    pub tool_changed: bool,
    pub initial_permissions_changed: bool,
    pub config_changed: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env_changes: BTreeMapDiff<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub file_changes: BTreeMapDiff<String, HashOf<crate::model::diff::AgentFile>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub plugin_changes: BTreeMapDiff<String, PluginInstallation>,
    pub binding_changed: bool,
    pub components_changed: bool,
    pub agents_changed: bool,
}

impl Diffable for ToolDeploymentConfig {
    type DiffResult = ToolDeploymentConfigDiff;

    fn diff(new: &Self, current: &Self) -> Result<Option<Self::DiffResult>, DiffError> {
        let definition_changed = new.definition != current.definition;
        let tool_changed = new.tool != current.tool;
        let initial_permissions_changed = new.initial_permissions != current.initial_permissions;
        let config_changed = new.config != current.config;
        let env_changes = new.env.diff_with_current(&current.env)?.unwrap_or_default();
        let file_changes = new
            .files_by_path
            .diff_with_current(&current.files_by_path)?
            .unwrap_or_default();
        let plugin_changes = new
            .plugins_by_installation_name
            .diff_with_current(&current.plugins_by_installation_name)?
            .unwrap_or_default();
        let binding_changed = new.binding != current.binding;
        let components_changed = new.components != current.components;
        let agents_changed = new.agents != current.agents;

        Ok(
            if definition_changed
                || tool_changed
                || initial_permissions_changed
                || config_changed
                || !env_changes.is_empty()
                || !file_changes.is_empty()
                || !plugin_changes.is_empty()
                || binding_changed
                || components_changed
                || agents_changed
            {
                Some(ToolDeploymentConfigDiff {
                    definition_changed,
                    tool_changed,
                    initial_permissions_changed,
                    config_changed,
                    env_changes,
                    file_changes,
                    plugin_changes,
                    binding_changed,
                    components_changed,
                    agents_changed,
                })
            } else {
                None
            },
        )
    }
}

impl Diffable for ToolBindingInput {
    type DiffResult = ToolBindingInput;

    fn diff(new: &Self, current: &Self) -> Result<Option<Self::DiffResult>, DiffError> {
        Ok((new != current).then(|| new.clone()))
    }
}

impl Hashable for Component {
    fn hash(&self) -> Result<Hash, DiffError> {
        hash_from_serialized_value(self)
    }
}

#[cfg(test)]
mod tests {
    use super::{Component, ToolDeploymentConfig};
    use crate::model::diff::hash::{Hash, Hashable};
    use crate::model::diff::{BTreeMapDiffValue, DiffForHashOf, Diffable};
    use crate::model::json::NormalizedJsonValue;
    use crate::model::tool::ToolBindingInput;
    use crate::schema::SchemaGraph;
    use crate::schema::tool::test_support::{empty_body, root};
    use crate::schema::tool::{CommandTree, ResourcePayload, ResourceReadSpec, Tool};
    use std::collections::BTreeMap;
    use test_r::test;

    fn tool_config(environment_binding: Option<ToolBindingInput>) -> ToolDeploymentConfig {
        ToolDeploymentConfig {
            tool: "grep".try_into().unwrap(),
            initial_permissions: Default::default(),
            definition: Tool {
                requires_filesystem: false,
                http_mount: None,
                version: "1.0.0".to_string(),
                commands: CommandTree { nodes: Vec::new() },
                schema: SchemaGraph::empty(),
            },
            config: NormalizedJsonValue::new(serde_json::json!({})),
            env: BTreeMap::new(),
            files_by_path: BTreeMap::new(),
            plugins_by_installation_name: BTreeMap::new(),
            binding: environment_binding.unwrap_or_default(),
            components: Default::default(),
            agents: Default::default(),
        }
    }

    fn component(tool_config: ToolDeploymentConfig) -> Component {
        Component {
            wasm_hash: Hash::empty(),
            package_metadata: None,
            oplog_processor_config: None,
            agent_types: BTreeMap::new(),
            component_config: super::ComponentConfig::default().into(),
            agent_type_provision_configs: BTreeMap::new(),
            tool_deployment_configs: BTreeMap::from([("grep".to_string(), tool_config.into())]),
            tool_middleware_deployment_configs: BTreeMap::new(),
        }
    }

    #[test]
    fn package_provenance_alone_changes_the_deployment_diff() {
        use crate::model::component::ComponentPackageMetadata;
        use crate::model::diff::{Deployment, DeploymentDiff};

        let local = component(tool_config(None));
        let mut packaged = local.clone();
        packaged.package_metadata = Some(ComponentPackageMetadata {
            source: "./fixture.tar".into(),
            package_digest: format!("sha256:{}", "12".repeat(32)),
            layer_digest: format!("sha256:{}", "34".repeat(32)),
            tool_guest_names: BTreeMap::new(),
        });
        assert_ne!(local.hash().unwrap(), packaged.hash().unwrap());
        for (current, new) in [(local.clone(), packaged.clone()), (packaged, local)] {
            let deployment = |component: Component| Deployment {
                components: BTreeMap::from([("tool".to_string(), component.into())]),
                ..Default::default()
            };
            let diff: DeploymentDiff = deployment(new)
                .diff_with_current(&deployment(current))
                .unwrap()
                .unwrap();
            assert!(matches!(
                diff.components.get("tool"),
                Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { diff }))
                    if diff.package_metadata_changed && !diff.wasm_changed
            ));
        }
    }

    #[test]
    fn processor_default_alone_changes_the_deployment_diff() {
        use super::OplogProcessorConfigDeclaration;
        use crate::model::agent::AgentConfigSource;
        use crate::model::diff::Deployment;
        use crate::schema::agent::AgentConfigDeclarationSchema;
        use crate::schema::{IntoSchema, SchemaType};

        let deployment = |default: u32| {
            let mut component = component(tool_config(None));
            component.oplog_processor_config = Some(OplogProcessorConfigDeclaration {
                schema: SchemaGraph::empty(),
                fields: vec![AgentConfigDeclarationSchema {
                    source: AgentConfigSource::Local,
                    path: vec!["limit".to_string()],
                    value_type: SchemaType::u32(),
                    default_value: Some(default.to_value()),
                }],
            });
            Deployment {
                components: BTreeMap::from([("processor".to_string(), component.into())]),
                ..Default::default()
            }
        };
        let current = deployment(3);
        let updated = deployment(7);
        assert_ne!(current.hash().unwrap(), updated.hash().unwrap());
        let diff = updated.diff_with_current(&current).unwrap().unwrap();
        assert!(matches!(
            diff.components.get("processor"),
            Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { diff }))
                if diff.oplog_processor_config_changed && !diff.wasm_changed
        ));
    }

    fn counter_agent_type(id_type: crate::schema::SchemaType) -> crate::schema::AgentTypeSchema {
        use crate::schema::agent::{
            AgentConstructorSchema, AgentTypeKind, AgentTypeSchema, InputSchema, NamedField,
        };
        AgentTypeSchema {
            type_name: crate::model::agent::AgentTypeName("Counter".to_string()),
            kind: AgentTypeKind::Regular,
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters([NamedField::user_supplied("id", id_type)]),
            },
            methods: Vec::new(),
            dependencies: Vec::new(),
            mode: crate::model::agent::AgentMode::Durable,
            serial: true,
            http_mount: None,
            snapshotting: crate::model::agent::Snapshotting::Disabled(golem_schema::Empty {}),
            config: Vec::new(),
            a2a: None,
        }
    }

    #[test]
    fn declaration_only_agent_type_change_changes_component_hash_and_diff() {
        let with_agent_type = |id_type| Component {
            agent_types: BTreeMap::from([(
                "Counter".to_string(),
                counter_agent_type(id_type).into(),
            )]),
            ..component(tool_config(None))
        };
        let current = with_agent_type(crate::schema::SchemaType::string());
        let new = with_agent_type(crate::schema::SchemaType::u64());

        assert_ne!(current.hash().unwrap(), new.hash().unwrap());
        let diff = new.diff_with_current(&current).unwrap().unwrap();
        assert!(!diff.wasm_changed);
        assert!(matches!(
            diff.agent_type_changes.get("Counter"),
            Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { diff }))
                if *diff == counter_agent_type(crate::schema::SchemaType::u64())
        ));
    }

    #[test]
    fn a2a_handler_metadata_changes_component_hash_and_diff() {
        let with_a2a = |handler: Option<&str>| {
            let mut agent_type = counter_agent_type(crate::schema::SchemaType::string());
            agent_type.a2a = handler.map(|handler| crate::model::agent::A2aDetails {
                handler: handler.to_string(),
                accepts: vec![],
                produces: vec![],
                skills: vec![],
            });
            Component {
                agent_types: BTreeMap::from([("Counter".to_string(), agent_type.into())]),
                ..component(tool_config(None))
            }
        };
        let without = with_a2a(None);
        let first = with_a2a(Some("on-message"));
        let second = with_a2a(Some("on-other-message"));

        assert_ne!(without.hash().unwrap(), first.hash().unwrap());
        assert_ne!(first.hash().unwrap(), second.hash().unwrap());
        for (new, current) in [(&first, &without), (&second, &first)] {
            let diff = new.diff_with_current(current).unwrap().unwrap();
            assert!(!diff.wasm_changed);
            assert!(matches!(
                diff.agent_type_changes.get("Counter"),
                Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { .. }))
            ));
        }
    }

    #[test]
    fn json_tool_field_changes_deployment_hash_and_definition_diff() {
        let mut current_config = tool_config(None);
        current_config.definition.schema.root =
            crate::schema::SchemaType::record(vec![crate::schema::NamedFieldType {
                name: "payload".to_string(),
                body: crate::schema::SchemaType::string(),
                metadata: Default::default(),
            }]);
        let mut new_config = current_config.clone();
        new_config.definition.schema.root =
            crate::schema::SchemaType::record(vec![crate::schema::NamedFieldType {
                name: "payload".to_string(),
                body: crate::schema::SchemaType::json(),
                metadata: Default::default(),
            }]);
        let current = component(current_config);
        let new = component(new_config);

        assert_ne!(current.hash().unwrap(), new.hash().unwrap());
        let diff = new.diff_with_current(&current).unwrap().unwrap();
        assert!(!diff.wasm_changed);
        assert!(matches!(
            diff.tool_deployment_config_changes.get("grep"),
            Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { diff }))
                if diff.definition_changed
        ));
    }

    #[test]
    fn resource_read_metadata_changes_component_hash_and_definition_diff() {
        use crate::schema::tool::{Doc, ErrorCase, ErrorKind, Formatter, ResultSpec, StreamSpec};
        let mut current_config = tool_config(None);
        let mut command = root("grep");
        let mut body = empty_body();
        let stream = StreamSpec {
            doc: Doc::default(),
            mime: vec!["text/plain".into()],
            required: false,
        };
        body.stdout = Some(stream.clone());
        body.stderr = Some(stream);
        body.result = Some(ResultSpec {
            type_: crate::schema::SchemaType::u32(),
            doc: Doc::default(),
            formatters: vec![Formatter {
                name: "json".into(),
                doc: Doc::default(),
            }],
            default_formatter: "json".into(),
        });
        body.errors = ["missing", "not-found"]
            .into_iter()
            .map(|name| ErrorCase {
                name: name.into(),
                doc: Doc::default(),
                kind: ErrorKind::RuntimeError,
                exit_code: 1,
                payload: None,
            })
            .collect();
        command.body = Some(body);
        current_config.definition.commands.nodes.push(command);
        let mut current = component(current_config.clone());

        for resource_read in [
            ResourceReadSpec {
                payload: ResourcePayload::Result,
                not_found: None,
            },
            ResourceReadSpec {
                payload: ResourcePayload::Stream("stdout".to_string()),
                not_found: None,
            },
            ResourceReadSpec {
                payload: ResourcePayload::Stream("stderr".to_string()),
                not_found: None,
            },
            ResourceReadSpec {
                payload: ResourcePayload::Result,
                not_found: None,
            },
            ResourceReadSpec {
                payload: ResourcePayload::Result,
                not_found: Some("missing".to_string()),
            },
            ResourceReadSpec {
                payload: ResourcePayload::Result,
                not_found: Some("not-found".to_string()),
            },
        ] {
            let mut new_config = current_config.clone();
            new_config.definition.commands.nodes[0]
                .body
                .as_mut()
                .unwrap()
                .resource_read = Some(resource_read);
            crate::schema::tool::validation::validate_tool(&new_config.definition).unwrap();
            let new = component(new_config);

            assert_ne!(current.hash().unwrap(), new.hash().unwrap());
            let diff = new.diff_with_current(&current).unwrap().unwrap();
            assert!(!diff.wasm_changed);
            assert!(matches!(
                diff.tool_deployment_config_changes.get("grep"),
                Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { diff }))
                    if diff.definition_changed
            ));

            current = new;
        }
    }

    #[test]
    fn binding_only_tool_change_changes_component_hash_and_produces_value_diff() {
        let current = component(tool_config(None));
        let new = component(tool_config(Some(ToolBindingInput {
            parameters: NormalizedJsonValue::new(serde_json::json!({"scope": "changed"})),
            ..Default::default()
        })));

        assert_ne!(current.hash().unwrap(), new.hash().unwrap());
        let diff = new.diff_with_current(&current).unwrap().unwrap();
        assert!(!diff.wasm_changed);
        assert!(matches!(
            diff.tool_deployment_config_changes.get("grep"),
            Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { diff }))
                if diff.binding_changed && !diff.definition_changed
        ));
    }

    #[test]
    fn component_binding_only_tool_change_changes_component_hash_and_produces_value_diff() {
        let mut current_config = tool_config(None);
        current_config
            .agents
            .insert(crate::model::agent::AgentTypeName("CoderAgent".to_string()));
        let mut new_config = current_config.clone();
        new_config
            .components
            .insert(crate::model::component::ComponentName(
                "CallerComponent".to_string(),
            ));
        let current = component(current_config);
        let new = component(new_config);

        assert_ne!(current.hash().unwrap(), new.hash().unwrap());
        let diff = new.diff_with_current(&current).unwrap().unwrap();
        assert!(!diff.wasm_changed);
        assert!(matches!(
            diff.tool_deployment_config_changes.get("grep"),
            Some(BTreeMapDiffValue::Update(DiffForHashOf::ValueDiff { diff }))
                if diff.components_changed
                    && !diff.agents_changed
                    && !diff.binding_changed
                    && !diff.definition_changed
        ));
    }

    #[test]
    fn selected_source_and_initial_card_each_change_the_component_hash() {
        let original = tool_config(None);
        let mut selected = original.clone();
        selected.tool = "other-source".try_into().unwrap();
        let diff = selected.diff_with_current(&original).unwrap().unwrap();
        assert!(diff.tool_changed);
        assert!(!diff.definition_changed);
        assert_ne!(selected.hash().unwrap(), original.hash().unwrap());

        let mut card = original.clone();
        card.initial_permissions.lower_bound.positive.push(
            crate::model::card::parse_polymorphic_permission(
                "filesystem(?agent) @ * : read : /data/**",
            )
            .unwrap(),
        );
        let diff = card.diff_with_current(&original).unwrap().unwrap();
        assert!(diff.initial_permissions_changed);
        assert!(!diff.binding_changed);
        assert_ne!(card.hash().unwrap(), original.hash().unwrap());
    }

    #[test]
    fn unchanged_tool_state_preserves_component_no_op() {
        let current = component(tool_config(Some(ToolBindingInput::default())));
        let new = component(tool_config(Some(ToolBindingInput::default())));

        assert!(new.diff_with_current(&current).unwrap().is_none());
    }
}

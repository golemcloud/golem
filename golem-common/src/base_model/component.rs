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

use crate::base_model::account::AccountId;
use crate::base_model::agent::AgentFileContentHash;
use crate::base_model::application::ApplicationId;
use crate::base_model::component_metadata::{ComponentMetadataDto, ConfigBindingOrigin};
use crate::base_model::diff;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::environment_plugin_grant::EnvironmentPluginGrantId;
use crate::base_model::json::NormalizedJsonValue;
use crate::base_model::path::{AgentFilePath, ArchiveFilePath};
use crate::base_model::plugin_registration::PluginRegistrationId;
use crate::base_model::tool::{ToolBindingInput, ToolName};
use crate::base_model::validate_lower_kebab_case_identifier;
use crate::model::agent::AgentTypeName;
use crate::model::card::recipient::RecipientPattern;
use crate::model::card::{
    PolymorphicCard, PolymorphicPermissionPattern, default_agent_initial_permission_grants,
};
use crate::schema::agent::AgentTypeSchema;
use crate::schema::tool::Tool;
use crate::{
    declare_enums, declare_revision, declare_structs, declare_transparent_newtypes, declare_unions,
    newtype_uuid,
};
use derive_more::Display;
use std::collections::BTreeMap;
use std::str::FromStr;

newtype_uuid!(
    ComponentId,
    wit_name: "component-id",
    wit_owner: "golem:core@2.0.0/types",
    golem_api_grpc::proto::golem::component::ComponentId
);

newtype_uuid!(
    PluginInstallationId,
    golem_api_grpc::proto::golem::component::PluginInstallationId
);

declare_revision!(ComponentRevision);

#[cfg(feature = "full")]
impl From<crate::base_model::component_metadata::ConfigBinding> for ConfigBindingDto {
    fn from(binding: crate::base_model::component_metadata::ConfigBinding) -> Self {
        let crate::base_model::component_metadata::ConfigBindingSource::Static(value) =
            binding.value_source;
        let json =
            crate::schema::render::to_json_value(value.graph(), value.root_type(), value.value())
                .expect("stored config binding must render to JSON");
        Self {
            path: binding.path,
            value: json.into(),
            origins: (!binding.origins.is_empty()).then_some(binding.origins),
        }
    }
}

declare_transparent_newtypes! {
    #[derive(Display, Eq, Hash, PartialOrd, Ord)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(transparent))]
    pub struct ComponentName(pub String);

    /// Priority of a given plugin. Plugins with a lower priority will be applied before plugins with a higher priority.
    /// There can only be a single plugin with a given priority installed to a component.
    #[derive(Copy, PartialOrd, Eq, Hash, Ord, Display)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(transparent))]
    pub struct PluginPriority(pub i32);
}

impl TryFrom<&str> for ComponentName {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.to_string().try_into()
    }
}

impl TryFrom<String> for ComponentName {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err("Component name cannot be empty".to_string());
        }

        if value.contains('@') {
            return Err("Component name cannot contain version suffix (@version)".to_string());
        }

        let parts: Vec<&str> = value.split(':').collect();
        if parts.len() != 2 {
            return Err("Component name must follow the format 'namespace:name'".to_string());
        }

        validate_lower_kebab_case_identifier("Namespace", parts[0])?;
        validate_lower_kebab_case_identifier("Name", parts[1])?;

        Ok(ComponentName(value))
    }
}

impl FromStr for ComponentName {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s)
    }
}

impl ComponentName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for ComponentName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

declare_structs! {
    /// Package origin supplied by the client. Only the Wasm layer digest is verified by Golem.
    #[derive(Eq)]
    pub struct ComponentPackageMetadata {
        pub source: String,
        pub package_digest: String,
        pub layer_digest: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        #[cfg_attr(feature = "full", oai(default))]
        pub tool_guest_names: BTreeMap<ToolName, ToolName>,
    }
}

crate::declare_datetime_struct! {
    crate::base_model::component::ComponentDto,
    [],
    [],
    [],
    pub struct ComponentDto {
        pub id: ComponentId,
        pub revision: ComponentRevision,
        pub environment_id: EnvironmentId,
        pub component_name: ComponentName,
        pub hash: diff::Hash,
        pub application_id: ApplicationId,
        pub account_id: AccountId,
        pub component_size: u64,
        pub metadata: ComponentMetadataDto,
        pub created_at: jiff::Timestamp => crate::model::poem::datetime::OpenApiTimestamp,
        pub wasm_hash: diff::Hash,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub package_metadata: Option<ComponentPackageMetadata>,
    }
}
declare_structs! {

    pub struct ComponentCreation {
        pub component_name: ComponentName,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub package_metadata: Option<ComponentPackageMetadata>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub component_provision_config: ComponentProvisionConfigCreation,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub agent_types: Vec<AgentTypeSchema>,
        /// Required when the Wasm exports an oplog processor, even if it declares no fields.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub oplog_processor_config: Option<crate::base_model::component_metadata::OplogProcessorConfigDeclaration>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfigCreation>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tools: Vec<Tool>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tool_deployment_configs: BTreeMap<ToolName, ToolDeploymentConfigCreation>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tool_middlewares: Vec<crate::schema::tool::ToolMiddleware>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tool_middleware_provision_configs: BTreeMap<crate::model::tool_middleware::ToolMiddlewareName, ToolProvisionConfigCreation>,
    }

    pub struct ComponentUpdate {
        pub current_revision: ComponentRevision,
        /// Only valid with a Wasm upload. A new Wasm upload without this field clears the origin.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub package_metadata: Option<ComponentPackageMetadata>,
        pub component_provision_config: Option<ComponentProvisionConfigCreation>,
        pub agent_types: Option<Vec<AgentTypeSchema>>,
        /// Required with new oplog processor Wasm. Omit when updating without Wasm.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub oplog_processor_config: Option<crate::base_model::component_metadata::OplogProcessorConfigDeclaration>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub agent_type_provision_config_updates: Option<BTreeMap<AgentTypeName, AgentTypeProvisionConfigUpdate>>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tools: Option<Vec<Tool>>,
        /// The complete set of declarations to retain. Omission preserves declarations;
        /// a supplied map removes declarations whose names are absent.
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tool_deployment_config_updates: Option<BTreeMap<ToolName, ToolDeploymentConfigUpdate>>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tool_middlewares: Option<Vec<crate::schema::tool::ToolMiddleware>>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub tool_middleware_provision_config_updates: Option<BTreeMap<crate::model::tool_middleware::ToolMiddlewareName, ToolProvisionConfigUpdate>>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub allow_incompatible_config: bool,
    }

    /// Provisioning input; the owner schema determines the stored value's type.
    pub struct ConfigBindingDto {
        pub path: Vec<String>,
        pub value: NormalizedJsonValue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "full", oai(skip_serializing_if_is_none))]
        pub origins: Option<Vec<ConfigBindingOrigin>>,
    }

    pub struct AgentTypeProvisionConfigCreation {
        pub initial_permissions: AgentTypeInitialPermissions,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub env: BTreeMap<String, String>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub config: Vec<ConfigBindingDto>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub plugin_installations: Vec<PluginInstallation>,
        /// key = source path inside uploaded archive; value specifies target path + permissions
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub files: BTreeMap<ArchiveFilePath, AgentFileOptions>,
    }

    #[derive(Default)]
    pub struct ComponentProvisionConfigCreation {
        pub initial_permissions: AgentTypeInitialPermissions,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub env: BTreeMap<String, String>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub plugin_installations: Vec<PluginInstallation>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub files: BTreeMap<ArchiveFilePath, AgentFileOptions>,
    }

    pub struct ToolDeploymentConfigCreation {
        pub tool: ToolName,
        pub provision: ToolProvisionConfigCreation,
        pub binding: ToolBindingInput,
        pub initial_permissions: AgentTypeInitialPermissions,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub components: std::collections::BTreeSet<ComponentName>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub agents: std::collections::BTreeSet<AgentTypeName>,
    }

    pub struct ToolProvisionConfigCreation {
        pub config: NormalizedJsonValue,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub env: BTreeMap<String, String>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub plugin_installations: Vec<PluginInstallation>,
        /// key = source path inside uploaded archive; value specifies target path + permissions
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub files: BTreeMap<ArchiveFilePath, AgentFileOptions>,
    }

    pub struct ToolDeploymentConfigUpdate {
        pub tool: Option<ToolName>,
        pub provision: Option<ToolProvisionConfigUpdate>,
        pub binding: Option<ToolBindingInput>,
        pub initial_permissions: Option<AgentTypeInitialPermissions>,
        pub components: Option<std::collections::BTreeSet<ComponentName>>,
        pub agents: Option<std::collections::BTreeSet<AgentTypeName>>,
    }

    pub struct ToolProvisionConfigUpdate {
        pub config: Option<NormalizedJsonValue>,
        pub env: Option<BTreeMap<String, String>>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub plugin_updates: Vec<PluginInstallationAction>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub files_to_add_or_update: BTreeMap<ArchiveFilePath, AgentFileOptions>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub files_to_remove: Vec<AgentFilePath>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub file_permission_updates: BTreeMap<AgentFilePath, AgentFilePermissions>,
    }

    #[derive(Default)]
    pub struct AgentTypeProvisionConfigUpdate {
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub initial_permissions: Option<AgentTypeInitialPermissions>,
        pub env: Option<BTreeMap<String, String>>,
        pub config: Option<Vec<ConfigBindingDto>>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub plugin_updates: Vec<PluginInstallationAction>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub files_to_add_or_update: BTreeMap<ArchiveFilePath, AgentFileOptions>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub files_to_remove: Vec<AgentFilePath>,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub file_permission_updates: BTreeMap<AgentFilePath, AgentFilePermissions>,
    }

    #[derive(Default, Eq)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct AgentTypeInitialPermissions {
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub lower_bound: AgentTypeInitialPermissionsBound,
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub upper_bound: AgentTypeInitialPermissionsBound,
    }

    #[derive(Default, Eq)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct AgentTypeInitialPermissionsBound {
        #[serde(
            default,
            deserialize_with = "crate::base_model::card::deserialize_polymorphic_permission_grants"
        )]
        #[cfg_attr(feature = "full", oai(default))]
        pub positive: Vec<PolymorphicPermissionPattern>,
        #[serde(
            default,
            deserialize_with = "crate::base_model::card::deserialize_polymorphic_permission_grants"
        )]
        #[cfg_attr(feature = "full", oai(default))]
        pub negative: Vec<PolymorphicPermissionPattern>,
    }

    pub struct AgentFileOptions {
        pub target_path: AgentFilePath,
        pub permissions: AgentFilePermissions,
    }

    pub struct PluginInstallation {
        pub installation_name: String,
        pub source: PluginInstallationSource,
        /// Plugins will be applied in order of increasing priority
        pub priority: PluginPriority,
        pub parameters: BTreeMap<String, String>,
    }

    /// An oplog processor that an environment plugin grant makes available.
    pub struct PluginGrantSource {
        pub environment_plugin_grant_id: EnvironmentPluginGrantId,
    }

    /// An oplog processor that is a component of the environment, for example one that an
    /// installed package unpacked into the application. The registry pins the component's
    /// revision that the environment has staged when it writes the installation.
    pub struct PluginComponentSource {
        pub component_name: ComponentName,
    }

    pub struct PluginInstallationUpdate {
        pub installation_name: String,
        pub new_priority: Option<PluginPriority>,
        pub new_parameters: Option<BTreeMap<String, String>>,
        /// Re-pins an installation from a component to the revision of its processor component
        /// that the environment has staged now. The re-pinned installation is a new
        /// installation: it gets a new installation ID and the updating account as its installer,
        /// and agents that run the earlier revision of the component keep the earlier one.
        #[serde(default)]
        #[cfg_attr(feature = "full", oai(default))]
        pub refresh_component: bool,
    }

    pub struct PluginUninstallation {
        pub installation_name: String,
    }

    #[derive(Eq)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct InstalledPlugin {
        pub installation_id: PluginInstallationId,
        pub installation_name: String,
        /// The grant that made the plugin available. Absent for an installation from a component.
        pub environment_plugin_grant_id: Option<EnvironmentPluginGrantId>,
        pub priority: PluginPriority,
        pub parameters: BTreeMap<String, String>,

        /// The registered plugin. Absent for an installation from a component.
        pub plugin_registration_id: Option<PluginRegistrationId>,
        /// The registered plugin's name, or the name of the processor component.
        pub plugin_name: String,
        /// The registered plugin's version, or the hex hash of the processor component revision.
        pub plugin_version: String,

        // oplog processor only
        pub oplog_processor_component_id: Option<ComponentId>,
        pub oplog_processor_component_revision: Option<ComponentRevision>,

        /// The account that installed the plugin. An oplog processor processes each batch with
        /// this account as its original caller.
        pub installed_by: AccountId,
    }

    #[derive(Eq)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    #[cfg_attr(feature = "full", desert(evolution()))]
    pub struct InitialAgentFile {
        pub content_hash: AgentFileContentHash,
        pub path: AgentFilePath,
        pub permissions: AgentFilePermissions,
        pub size: u64,
    }

}

impl InstalledPlugin {
    /// Whether both installations install the same processor: the same grant, or the same
    /// revision of the same processor component. An installation ID names one processor
    /// worker per environment, so it never spans two revisions of a processor component.
    pub fn has_same_source(&self, other: &Self) -> bool {
        match (
            &self.environment_plugin_grant_id,
            &other.environment_plugin_grant_id,
        ) {
            (Some(left), Some(right)) => left == right,
            (None, None) => {
                self.oplog_processor_component_id == other.oplog_processor_component_id
                    && self.oplog_processor_component_revision
                        == other.oplog_processor_component_revision
            }
            _ => false,
        }
    }
}

impl AgentTypeInitialPermissions {
    pub fn from_patterns(
        lower_positive: Vec<PolymorphicPermissionPattern>,
        lower_negative: Vec<PolymorphicPermissionPattern>,
        upper_positive: Vec<PolymorphicPermissionPattern>,
        upper_negative: Vec<PolymorphicPermissionPattern>,
    ) -> Self {
        Self {
            lower_bound: AgentTypeInitialPermissionsBound {
                positive: lower_positive,
                negative: lower_negative,
            },
            upper_bound: AgentTypeInitialPermissionsBound {
                positive: upper_positive,
                negative: upper_negative,
            },
        }
    }

    pub fn default_for_recipient(recipient: RecipientPattern) -> Self {
        Self::from_patterns(
            default_agent_initial_permission_grants(recipient),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
    }

    pub fn to_polymorphic_card(&self) -> PolymorphicCard {
        PolymorphicCard {
            card_id: crate::model::card::CardId::new(),
            parent_ids: Vec::new(),
            lower_positive: self.lower_bound.positive.clone(),
            lower_negative: self.lower_bound.negative.clone(),
            upper_positive: self.upper_bound.positive.clone(),
            upper_negative: self.upper_bound.negative.clone(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
        }
    }
}

declare_unions! {
    pub enum PluginInstallationSource {
        Grant(PluginGrantSource),
        Component(PluginComponentSource),
    }

    pub enum PluginInstallationAction {
        Install(PluginInstallation),
        Uninstall(PluginUninstallation),
        Update(PluginInstallationUpdate),
    }
}

declare_enums! {
    #[derive(Default)]
    #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
    pub enum AgentFilePermissions {
        #[default]
        ReadOnly,
        ReadWrite,
    }
}

impl AgentFilePermissions {
    pub fn as_compact_str(&self) -> &'static str {
        match self {
            AgentFilePermissions::ReadOnly => "ro",
            AgentFilePermissions::ReadWrite => "rw",
        }
    }
    pub fn from_compact_str(s: &str) -> Result<Self, String> {
        match s {
            "ro" => Ok(AgentFilePermissions::ReadOnly),
            "rw" => Ok(AgentFilePermissions::ReadWrite),
            _ => Err(format!("Unknown permissions: {s}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentTypeInitialPermissions, AgentTypeProvisionConfigCreation, ComponentCreation,
        ComponentProvisionConfigCreation, ConfigBindingDto,
    };
    use crate::model::agent::AgentTypeName;
    use crate::model::card::recipient::RecipientPattern;
    use crate::model::component::ComponentName;
    use crate::model::component_metadata::ConfigBindingOrigin;
    use std::collections::BTreeMap;
    use test_r::test;

    #[test]
    fn initial_permission_creation_renders_typed_default_card() {
        let creation = AgentTypeInitialPermissions::default_for_recipient(RecipientPattern::Any);

        assert_eq!(
            creation
                .lower_bound
                .positive
                .into_iter()
                .map(|p| p.render().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "filesystem(?agent) @ * : * : /**",
                "network() @ * : * : *",
                "env(?agent) @ * : * : *",
                "oplog(?agent) @ * : * : *",
                "config(?agent) @ * : * : *",
                "secret(?env) @ * : * : *",
                "agent(?env/*/*) @ * : * : *",
                "environment(?env) @ * : * : *",
                "component(?component) @ * : * : *",
                "tool(?env/*) @ * : * : *",
                "kv(?env) @ * : * : *.**",
                "blob(?env) @ * : * : *.**",
                "rdbms(?env) @ * : * : *.*.*",
                "card(?account) @ * : * : *",
            ]
        );
    }

    #[cfg(feature = "full")]
    #[test]
    fn component_creation_with_initial_permission_parses_from_openapi_json() {
        let origin = ConfigBindingOrigin {
            value_path: vec!["timeout".into()],
            location: crate::base_model::component_metadata::ConfigOriginLocation::Manifest {
                file: "config/golem.yaml".into(),
            },
            source_path: vec!["config".into(), "local".into(), "timeout".into()],
            layer: "application".into(),
        };
        let creation = ComponentCreation {
            package_metadata: None,
            component_name: ComponentName("counter:ts-main".to_string()),
            component_provision_config: ComponentProvisionConfigCreation::default(),
            agent_types: Vec::new(),
            oplog_processor_config: None,
            agent_type_provision_configs: BTreeMap::from([(
                AgentTypeName("CounterAgent".to_string()),
                AgentTypeProvisionConfigCreation {
                    initial_permissions: AgentTypeInitialPermissions::default_for_recipient(
                        RecipientPattern::Agent {
                            account: crate::model::account::AccountEmail::new("initial@user"),
                            application: crate::model::application::ApplicationName(
                                "counter".to_string(),
                            ),
                            environment: crate::model::environment::EnvironmentName(
                                "local".to_string(),
                            ),
                            component: ComponentName("counter:ts-main".to_string()),
                            agent_type: AgentTypeName("CounterAgent".to_string()),
                        },
                    ),
                    env: BTreeMap::new(),
                    config: vec![
                        ConfigBindingDto {
                            path: vec!["attempts".into()],
                            value: serde_json::json!(3).into(),
                            origins: None,
                        },
                        ConfigBindingDto {
                            path: vec!["settings".into()],
                            value: serde_json::json!({"timeout": 1500}).into(),
                            origins: Some(vec![origin]),
                        },
                    ],
                    plugin_installations: Vec::new(),
                    files: BTreeMap::new(),
                },
            )]),
            tools: Vec::new(),
            tool_deployment_configs: BTreeMap::new(),
            tool_middlewares: Vec::new(),
            tool_middleware_provision_configs: BTreeMap::new(),
        };
        for value in [
            serde_json::to_value(&creation).unwrap(),
            poem_openapi::types::ToJSON::to_json(&creation).unwrap(),
        ] {
            assert!(
                value["agentTypeProvisionConfigs"]["CounterAgent"]["config"][0]
                    .get("origins")
                    .is_none()
            );
            assert!(value.get("configSchema").is_none());
            assert!(value["componentProvisionConfig"].get("config").is_none());
            let parsed =
                <ComponentCreation as poem_openapi::types::ParseFromJSON>::parse_from_json(Some(
                    value.clone(),
                ))
                .unwrap();
            let serde_parsed: ComponentCreation = serde_json::from_value(value).unwrap();
            for parsed in [parsed, serde_parsed] {
                assert_eq!(
                    parsed.agent_type_provision_configs,
                    creation.agent_type_provision_configs
                );
            }
        }
    }
}

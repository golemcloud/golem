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

use crate::base_model::account::{AccountEmail, AccountId};
use crate::base_model::agent_config::CanonicalAgentConfigPath;
use crate::base_model::agent_secret::CanonicalAgentSecretPath;
use crate::base_model::component::{InitialAgentFile, InstalledPlugin};
use crate::base_model::diff::Hash;
use crate::base_model::json::NormalizedJsonValue;
use crate::base_model::validate_lower_kebab_case_identifier;
use crate::model::agent::AgentTypeName;
use crate::model::component::{ComponentId, ComponentName, ComponentRevision};
use crate::model::deployment::DeploymentRevision;
#[cfg(feature = "full")]
use crate::model::entity::{
    EntityActivation, EntityActivationPolicy, EntityInvocationPlan, EntityInvocationPlanLayer,
    ExecutableTarget, FilesystemCapability, ToolMiddlewareName,
};
use crate::model::tool_release::{ToolReleaseId, ToolReleaseReference};
use crate::schema::conversion::{FromSchema, FromSchemaError};
use crate::schema::schema_value::SchemaValue;
use crate::schema::tool::Tool;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::str::FromStr;

crate::declare_revision!(ToolDeclarationRevision);

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    golem_schema_derive::IntoSchema,
)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::NewType)
)]
#[cfg_attr(feature = "full", desert(transparent))]
#[cfg_attr(
    feature = "full",
    oai(from_json = false, from_parameter = false, from_multipart = false)
)]
#[serde(try_from = "String", into = "String")]
#[schema(transparent)]
pub struct ToolName(String);

impl FromSchema for ToolName {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        Self::try_from(String::from_value(value)?).map_err(FromSchemaError::custom)
    }
}

impl ToolName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl Display for ToolName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl TryFrom<&str> for ToolName {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        validate_lower_kebab_case_identifier("Tool name", value)?;
        Ok(Self(value.to_string()))
    }
}

impl TryFrom<String> for ToolName {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

impl FromStr for ToolName {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value)
    }
}

impl From<ToolName> for String {
    fn from(value: ToolName) -> Self {
        value.0
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::ParseFromJSON for ToolName {
    fn parse_from_json(value: Option<serde_json::Value>) -> poem_openapi::types::ParseResult<Self> {
        let raw = <String as poem_openapi::types::ParseFromJSON>::parse_from_json(value)
            .map_err(poem_openapi::types::ParseError::propagate)?;
        Self::try_from(raw).map_err(poem_openapi::types::ParseError::custom)
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::ParseFromParameter for ToolName {
    fn parse_from_parameter(value: &str) -> poem_openapi::types::ParseResult<Self> {
        Self::try_from(value).map_err(poem_openapi::types::ParseError::custom)
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::ParseFromMultipartField for ToolName {
    async fn parse_from_multipart(
        field: Option<poem::web::Field>,
    ) -> poem_openapi::types::ParseResult<Self> {
        let raw =
            <String as poem_openapi::types::ParseFromMultipartField>::parse_from_multipart(field)
                .await
                .map_err(poem_openapi::types::ParseError::propagate)?;
        Self::try_from(raw).map_err(poem_openapi::types::ParseError::custom)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "kind", content = "keys", rename_all = "camelCase")]
pub enum SecretKeyScope {
    #[default]
    All,
    Keys(BTreeSet<CanonicalAgentSecretPath>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "kind", content = "keys", rename_all = "camelCase")]
pub enum ConfigKeyScope {
    #[default]
    All,
    Keys(BTreeSet<CanonicalAgentConfigPath>),
}

impl ConfigKeyScope {
    pub fn contains(&self, key: &CanonicalAgentConfigPath) -> bool {
        match self {
            Self::All => true,
            Self::Keys(keys) => keys.contains(key),
        }
    }

    pub fn intersection(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, value) | (value, Self::All) => value.clone(),
            (Self::Keys(left), Self::Keys(right)) => {
                Self::Keys(left.intersection(right).cloned().collect())
            }
        }
    }
}

impl SecretKeyScope {
    pub fn contains(&self, key: &CanonicalAgentSecretPath) -> bool {
        match self {
            Self::All => true,
            Self::Keys(keys) => keys.contains(key),
        }
    }

    pub fn intersection(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, value) | (value, Self::All) => value.clone(),
            (Self::Keys(left), Self::Keys(right)) => {
                Self::Keys(left.intersection(right).cloned().collect())
            }
        }
    }

    pub fn is_subset_of(&self, other: &Self) -> bool {
        match (self, other) {
            (_, Self::All) => true,
            (Self::All, Self::Keys(_)) => false,
            (Self::Keys(left), Self::Keys(right)) => left.is_subset(right),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ToolBindingInput {
    pub version: Option<String>,
    pub parameters: NormalizedJsonValue,
    pub account: Option<AccountEmail>,
    pub config_keys_readable: ConfigKeyScope,
    pub secret_keys_readable: SecretKeyScope,
    pub secret_keys_revealable: SecretKeyScope,
    #[serde(default)]
    #[cfg_attr(feature = "full", desert(default), oai(default))]
    pub filesystem_access: ToolFilesystemAccess,
    /// `None` means no middleware list was authored; `Some([])` explicitly clears the
    /// per-tool list when combined with `Replace`.
    #[serde(default)]
    #[cfg_attr(feature = "full", desert(default), oai(default))]
    pub middleware: Option<Vec<crate::base_model::tool_middleware::ToolMiddlewareInstallation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "full", desert(default), oai(default))]
    pub middleware_merge_mode: Option<crate::base_model::tool_middleware::ToolMiddlewareMergeMode>,
}

impl Default for ToolBindingInput {
    fn default() -> Self {
        Self {
            version: None,
            parameters: NormalizedJsonValue::new(serde_json::json!({})),
            account: None,
            config_keys_readable: ConfigKeyScope::All,
            secret_keys_readable: SecretKeyScope::All,
            secret_keys_revealable: SecretKeyScope::All,
            filesystem_access: ToolFilesystemAccess::Unset,
            middleware: None,
            middleware_merge_mode: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ToolProvisionConfig {
    pub config: NormalizedJsonValue,
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub plugins: Vec<InstalledPlugin>,
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub files: Vec<InitialAgentFile>,
}

impl Default for ToolProvisionConfig {
    fn default() -> Self {
        Self {
            config: NormalizedJsonValue::new(serde_json::json!({})),
            env: BTreeMap::new(),
            plugins: Vec::new(),
            files: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub enum ToolFilesystemAccess {
    #[default]
    Unset,
    Allowed,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct ToolDeclarationConfig {
    pub provision: ToolProvisionConfig,
    pub binding: ToolBindingInput,
    pub initial_permissions: crate::model::component::AgentTypeInitialPermissions,
    /// Names of the declarations that a component-backed tool body can reach, pinned with the
    /// declaration revision.
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub tools: BTreeSet<ToolName>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct ToolDeploymentMetadata {
    pub definition: Tool,
    pub configuration: ToolDeclarationConfig,
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub components: BTreeSet<ComponentName>,
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub agents: BTreeSet<AgentTypeName>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct RemoteToolDeployment {
    pub name: ToolName,
    pub release: ToolReleaseReference,
    pub configuration: ToolDeclarationConfig,
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub components: BTreeSet<ComponentName>,
    #[serde(default)]
    #[cfg_attr(feature = "full", oai(default))]
    pub agents: BTreeSet<AgentTypeName>,
}

pub const TOOL_METADATA_WIT_VERSION: &str = "0.1.0";

/// Email of the account that owns the built-in tool releases of a server with the default
/// configuration.
pub const BUILTIN_TOOL_OWNER_ACCOUNT_EMAIL: &str = "builtin-tool-owner@golem.cloud";

/// Name of the built-in `bash` tool release that a server provisions.
pub const BUILTIN_BASH_TOOL_NAME: &str = "bash";

/// Version of the built-in `bash` tool release that a server provisions.
pub const BUILTIN_BASH_TOOL_VERSION: &str = "0.4.0";

/// A built-in tool release that the CLI adds to every deployment, bound to every agent type,
/// unless the environment opts out of the default tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultTool {
    pub name: &'static str,
    pub version: &'static str,
    pub filesystem_access: ToolFilesystemAccess,
}

pub const DEFAULT_TOOLS: &[DefaultTool] = &[DefaultTool {
    name: BUILTIN_BASH_TOOL_NAME,
    version: BUILTIN_BASH_TOOL_VERSION,
    filesystem_access: ToolFilesystemAccess::Allowed,
}];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::NewType)
)]
#[cfg_attr(feature = "full", desert(transparent))]
#[cfg_attr(
    feature = "full",
    oai(from_json = false, from_parameter = false, from_multipart = false)
)]
#[serde(try_from = "String", into = "String")]
pub struct HostToolId(String);

impl HostToolId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HostToolId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate_lower_kebab_case_identifier("Host tool id", &value)?;
        Ok(Self(value))
    }
}

impl From<HostToolId> for String {
    fn from(value: HostToolId) -> Self {
        value.0
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::ParseFromJSON for HostToolId {
    fn parse_from_json(value: Option<serde_json::Value>) -> poem_openapi::types::ParseResult<Self> {
        let raw = <String as poem_openapi::types::ParseFromJSON>::parse_from_json(value)
            .map_err(poem_openapi::types::ParseError::propagate)?;
        Self::try_from(raw).map_err(poem_openapi::types::ParseError::custom)
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::ParseFromParameter for HostToolId {
    fn parse_from_parameter(value: &str) -> poem_openapi::types::ParseResult<Self> {
        Self::try_from(value.to_string()).map_err(poem_openapi::types::ParseError::custom)
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::ParseFromMultipartField for HostToolId {
    async fn parse_from_multipart(
        field: Option<poem::web::Field>,
    ) -> poem_openapi::types::ParseResult<Self> {
        let raw =
            <String as poem_openapi::types::ParseFromMultipartField>::parse_from_multipart(field)
                .await
                .map_err(poem_openapi::types::ParseError::propagate)?;
        Self::try_from(raw).map_err(poem_openapi::types::ParseError::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ToolSource {
    Component {
        #[serde(rename = "componentId")]
        component_id: ComponentId,
        #[serde(rename = "componentRevision")]
        component_revision: ComponentRevision,
        #[serde(rename = "componentName")]
        component_name: ComponentName,
    },
    Host {
        #[serde(rename = "hostToolId")]
        host_tool_id: HostToolId,
        #[serde(rename = "implementationVersion")]
        implementation_version: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct RegisteredTool {
    pub type_id: crate::model::type_id::TypeId,
    pub declaration_revision: ToolDeclarationRevision,
    #[serde(flatten)]
    #[cfg_attr(feature = "full", oai(flatten))]
    pub registration: ToolRegistration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct ToolRegistration {
    pub name: ToolName,
    /// Set only for a protected release of the built-in shell.
    pub shell: bool,
    pub deployment_revision: DeploymentRevision,
    #[serde(default)]
    #[cfg_attr(feature = "full", desert(default))]
    pub release_id: Option<ToolReleaseId>,
    pub definition: Tool,
    pub configuration: ToolDeclarationConfig,
    pub source: ToolSource,
    pub owner_account_id: AccountId,
    pub owner_account_email: AccountEmail,
    pub metadata_version: String,
    #[serde(default)]
    #[cfg_attr(feature = "full", desert(default))]
    pub metadata_digest: Hash,
    /// The card that the registry issued from `configuration.initialPermissions` within the
    /// deployer's delegation, pinned with the declaration revision. `None` when the declaration
    /// grants no initial permissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_card: Option<crate::base_model::card::PolymorphicCard>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[serde(rename_all = "camelCase")]
pub struct CompiledToolBinding {
    pub deployment_revision: DeploymentRevision,
    #[serde(default)]
    #[cfg_attr(feature = "full", desert(default))]
    pub release_id: Option<ToolReleaseId>,
    pub owner: ToolBindingOwner,
    pub tool_name: ToolName,
    pub version: String,
    pub metadata_version: String,
    #[serde(default)]
    #[cfg_attr(feature = "full", desert(default))]
    pub metadata_digest: Hash,
    pub account_id: AccountId,
    pub account_email: AccountEmail,
    pub parameters: NormalizedJsonValue,
    pub config_keys_readable: ConfigKeyScope,
    pub secret_keys_readable: SecretKeyScope,
    pub secret_keys_revealable: SecretKeyScope,
    #[serde(default)]
    #[cfg_attr(feature = "full", desert(default))]
    pub filesystem_access: ToolFilesystemAccess,
    pub source: ToolSource,
    /// The built-in shell: a command that it runs is a call of the agent or tool that calls or
    /// hosts it, so the shell itself never appears as a caller. Only the registry sets it, for a
    /// release of the built-in `bash` tool.
    pub shell: bool,
}

/// The exact registration and binding accepted for a tool invocation.
///
/// Persisting this value with the invocation pins execution and replay to the accepted
/// deployment rather than resolving whichever deployment happens to be current later.
#[cfg(feature = "full")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, desert_rust::BinaryCodec)]
#[desert(evolution())]
#[serde(rename_all = "camelCase")]
pub struct ToolActivationSnapshot {
    pub declaration_revision: ToolDeclarationRevision,
    pub registered_tool: ToolRegistration,
    pub binding: CompiledToolBinding,
    pub filesystem: FilesystemCapability,
    pub middleware_chain: Option<crate::model::tool_middleware::CompiledToolMiddlewareChain>,
    pub mcp_import: Option<Box<crate::model::entity::McpImportActivation>>,
}

#[cfg(feature = "full")]
#[derive(Clone, Debug, PartialEq)]
pub enum ToolDispatchTarget {
    Component(EntityActivation),
    Host {
        host_tool_id: HostToolId,
        implementation_version: String,
        deployment_revision: DeploymentRevision,
        provision: ToolProvisionConfig,
        binding: Box<CompiledToolBinding>,
        filesystem: FilesystemCapability,
        mcp_import: Option<Box<crate::model::entity::McpImportActivation>>,
    },
}

#[cfg(feature = "full")]
impl ToolActivationSnapshot {
    pub fn registered_tool(&self) -> &ToolRegistration {
        &self.registered_tool
    }

    /// One delivery stream per installation, in tool then middleware occurrence order.
    /// A middleware installation can occur more than once in the chain.
    pub fn processor_plugins(&self) -> impl Iterator<Item = &InstalledPlugin> {
        let mut seen = std::collections::HashSet::new();
        self.registered_tool
            .configuration
            .provision
            .plugins
            .iter()
            .chain(
                self.middleware_chain
                    .iter()
                    .flat_map(|chain| &chain.occurrences)
                    .flat_map(|occurrence| &occurrence.provision.plugins),
            )
            .filter(move |plugin| seen.insert(plugin.installation_id))
    }

    pub fn binding(&self) -> &CompiledToolBinding {
        &self.binding
    }

    pub fn filesystem(&self) -> FilesystemCapability {
        self.filesystem
    }

    pub fn middleware_chain(
        &self,
    ) -> Option<&crate::model::tool_middleware::CompiledToolMiddlewareChain> {
        self.middleware_chain.as_ref()
    }

    pub fn effective_definition(&self) -> &Tool {
        self.middleware_chain
            .as_ref()
            .map(|chain| &chain.effective_definition)
            .unwrap_or(&self.registered_tool.definition)
    }

    /// Materializes the deployment-selected chain into the durable invocation plan.
    pub fn runtime_plan(&self) -> Result<EntityInvocationPlan, String> {
        let mut layers = Vec::new();
        if let Some(chain) = &self.middleware_chain {
            for occurrence in &chain.occurrences {
                let crate::model::tool_middleware::ToolMiddlewareSource::Component {
                    component_id,
                    component_revision,
                    ..
                } = &occurrence.middleware.source;
                let filesystem = filesystem_capability(
                    occurrence.filesystem_access,
                    &occurrence.provision,
                    false,
                )?;
                let activation = EntityActivation::new(
                    ExecutableTarget::new(*component_id, *component_revision),
                    occurrence.middleware.deployment_revision,
                    EntityActivationPolicy::ToolMiddleware {
                        middleware_name: ToolMiddlewareName::try_from(
                            occurrence.middleware.definition.name.as_str(),
                        )?,
                        provision: occurrence.provision.clone(),
                        config_keys_readable: occurrence.config_keys_readable.clone(),
                        secret_keys_readable: occurrence.secret_keys_readable.clone(),
                        secret_keys_revealable: occurrence.secret_keys_revealable.clone(),
                        filesystem_access: occurrence.filesystem_access,
                    },
                    filesystem,
                )?;
                layers.push(EntityInvocationPlanLayer::Middleware {
                    activation,
                    parameters: occurrence.parameters.clone(),
                    skip_on_cache_hit: occurrence.middleware.definition.skip_on_cache_hit,
                    expected_definition: occurrence.expected_definition.clone(),
                    presented_definition: occurrence.presented_definition.clone(),
                    next_effective_definition: occurrence.next_effective_definition.clone(),
                    compatibility: occurrence.compatibility.clone(),
                });
            }
        }
        let policy = EntityActivationPolicy::Tool {
            implementation_name: ToolName::try_from(
                self.registered_tool
                    .definition
                    .name()
                    .ok_or("unnamed tool implementation")?,
            )?,
            provision: self.registered_tool.configuration.provision.clone(),
            binding: Box::new(self.binding.clone()),
            mcp_import: self.mcp_import.clone(),
        };
        let leaf = match &self.registered_tool.source {
            ToolSource::Component {
                component_id,
                component_revision,
                ..
            } => EntityActivation::new(
                ExecutableTarget::new(*component_id, *component_revision),
                self.registered_tool.deployment_revision,
                policy,
                self.filesystem,
            ),
            ToolSource::Host {
                host_tool_id,
                implementation_version,
            } => EntityActivation::new_host(
                host_tool_id.clone(),
                implementation_version.clone(),
                self.registered_tool.deployment_revision,
                policy,
                self.filesystem,
            ),
        }?;
        layers.push(EntityInvocationPlanLayer::Tool { activation: leaf });
        EntityInvocationPlan::new(layers)
    }

    pub fn into_dispatch_target(self) -> Result<ToolDispatchTarget, String> {
        match self.registered_tool.source {
            ToolSource::Component {
                component_id,
                component_revision,
                ..
            } => EntityActivation::new(
                ExecutableTarget::new(component_id, component_revision),
                self.registered_tool.deployment_revision,
                EntityActivationPolicy::Tool {
                    implementation_name: ToolName::try_from(
                        self.registered_tool
                            .definition
                            .name()
                            .ok_or("unnamed tool implementation")?,
                    )?,
                    provision: self.registered_tool.configuration.provision,
                    binding: Box::new(self.binding),
                    mcp_import: self.mcp_import,
                },
                self.filesystem,
            )
            .map(ToolDispatchTarget::Component),
            ToolSource::Host {
                host_tool_id,
                implementation_version,
            } => Ok(ToolDispatchTarget::Host {
                host_tool_id,
                implementation_version,
                deployment_revision: self.registered_tool.deployment_revision,
                provision: self.registered_tool.configuration.provision,
                binding: Box::new(self.binding),
                filesystem: self.filesystem,
                mcp_import: self.mcp_import,
            }),
        }
    }
}

#[cfg(feature = "full")]
pub fn filesystem_capability(
    access: ToolFilesystemAccess,
    provision: &ToolProvisionConfig,
    requires_filesystem: bool,
) -> Result<FilesystemCapability, String> {
    filesystem_capability_for(access, !provision.files.is_empty(), requires_filesystem)
}

#[cfg(feature = "full")]
fn filesystem_capability_for(
    access: ToolFilesystemAccess,
    has_provisioned_files: bool,
    requires_filesystem: bool,
) -> Result<FilesystemCapability, String> {
    match (access, !has_provisioned_files, requires_filesystem) {
        (ToolFilesystemAccess::Allowed, _, _) | (ToolFilesystemAccess::Unset, false, _) => {
            Ok(FilesystemCapability::Capable)
        }
        (ToolFilesystemAccess::Denied, _, true) => Err(
            "tool requires filesystem access but filesystemAccess is denied; set filesystemAccess: allowed"
                .to_string(),
        ),
        (ToolFilesystemAccess::Denied, false, false) => {
            Err("filesystem-denied tool cannot provision files".to_string())
        }
        (ToolFilesystemAccess::Unset, true, true) => Err(
            "tool requires filesystem access but no files are provisioned; set filesystemAccess: allowed"
                .to_string(),
        ),
        (ToolFilesystemAccess::Denied | ToolFilesystemAccess::Unset, true, false) => {
            Ok(FilesystemCapability::Incapable)
        }
    }
}

#[cfg(test)]
mod filesystem_capability_tests {
    use super::*;
    use test_r::test;

    #[test]
    fn filesystem_policy_matrix_covers_access_provisioning_and_requirement() {
        use FilesystemCapability::{Capable, Incapable};
        use ToolFilesystemAccess::{Allowed, Denied, Unset};

        let cases = [
            (Allowed, false, false, Ok(Capable)),
            (Allowed, false, true, Ok(Capable)),
            (Allowed, true, false, Ok(Capable)),
            (Allowed, true, true, Ok(Capable)),
            (Unset, false, false, Ok(Incapable)),
            (Unset, false, true, Err("set filesystemAccess: allowed")),
            (Unset, true, false, Ok(Capable)),
            (Unset, true, true, Ok(Capable)),
            (Denied, false, false, Ok(Incapable)),
            (Denied, false, true, Err("set filesystemAccess: allowed")),
            (
                Denied,
                true,
                false,
                Err("filesystem-denied tool cannot provision files"),
            ),
            (Denied, true, true, Err("set filesystemAccess: allowed")),
        ];

        for (access, provisioned, required, expected) in cases {
            let actual = filesystem_capability_for(access, provisioned, required);
            match expected {
                Ok(expected) => assert_eq!(actual, Ok(expected)),
                Err(expected) => assert!(
                    actual.is_err_and(|error| error.contains(expected)),
                    "unexpected result for access={access:?}, provisioned={provisioned}, required={required}"
                ),
            }
        }
    }
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "type", content = "value")]
pub enum SerializableToolError {
    InvalidToolName(String),
    InvalidCommandPath(Vec<String>),
    InvalidInput(String),
    ConstraintViolation(String),
    InvalidResult(String),
    CustomError(Box<SerializableCustomToolError>),
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct SerializableCustomToolError {
    pub name: String,
    pub payload: crate::schema::TypedSchemaValue,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "type", content = "value")]
pub enum SerializableToolRpcError {
    ProtocolError(String),
    Denied(String),
    NotFound(String),
    RemoteInternalError(String),
    RemoteToolError(Box<SerializableToolError>),
    Cancelled,
    ResourceExhausted(String),
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct SerializableToolInvocationResult {
    pub result: Option<Box<crate::schema::TypedSchemaValue>>,
}

/// Internal invocation value lowered onto the ordinary durable-stream transport.
#[derive(Clone, Debug, golem_schema_derive::FromSchema)]
pub struct ToolInvocationInput {
    pub arguments: crate::schema::TypedSchemaValue,
    pub stdin: Option<golem_schema::schema::SchemaValueStream>,
}

/// Internal result value. Output handles can be registered before the outcome is ready.
#[derive(Clone, Debug, golem_schema_derive::FromSchema)]
pub struct ToolInvocationOutput {
    pub outcome: Result<SerializableToolInvocationResult, SerializableToolRpcError>,
    pub stdout: Option<golem_schema::schema::SchemaValueStream>,
    pub stderr: Option<golem_schema::schema::SchemaValueStream>,
}

impl crate::schema::conversion::IntoSchema for ToolInvocationInput {
    fn type_id() -> crate::schema::TypeId {
        crate::schema::TypeId::new("golem.internal.ToolInvocationInput")
    }

    fn register_in(builder: &mut crate::schema::SchemaBuilder) -> crate::schema::SchemaType {
        use crate::schema::{NamedFieldType, SchemaType, TypedSchemaValue};
        SchemaType::record(vec![
            NamedFieldType {
                name: "arguments".into(),
                body: TypedSchemaValue::register_in(builder),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "stdin".into(),
                body: SchemaType::option(SchemaType::stream(Some(SchemaType::u8()))),
                metadata: Default::default(),
            },
        ])
    }

    fn to_value(&self) -> crate::schema::SchemaValue {
        crate::schema::SchemaValue::Record {
            fields: vec![self.arguments.to_value(), self.stdin.to_value()],
        }
    }
}

impl crate::schema::conversion::IntoSchema for ToolInvocationOutput {
    fn type_id() -> crate::schema::TypeId {
        crate::schema::TypeId::new("golem.internal.ToolInvocationOutput")
    }

    fn register_in(builder: &mut crate::schema::SchemaBuilder) -> crate::schema::SchemaType {
        use crate::schema::{NamedFieldType, SchemaType};
        SchemaType::record(vec![
            NamedFieldType { name: "outcome".into(), body: Result::<SerializableToolInvocationResult, SerializableToolRpcError>::register_in(builder), metadata: Default::default() },
            NamedFieldType { name: "stdout".into(), body: SchemaType::option(SchemaType::stream(Some(SchemaType::u8()))), metadata: Default::default() },
            NamedFieldType { name: "stderr".into(), body: SchemaType::option(SchemaType::stream(Some(SchemaType::u8()))), metadata: Default::default() },
        ])
    }

    fn to_value(&self) -> crate::schema::SchemaValue {
        crate::schema::SchemaValue::Record {
            fields: vec![
                self.outcome.to_value(),
                self.stdout.to_value(),
                self.stderr.to_value(),
            ],
        }
    }
}

/// A [`SerializableToolInvocationResult`] without the schema of its value.
#[cfg(feature = "full")]
#[derive(Clone, Debug, golem_schema_derive::IntoSchema, golem_schema_derive::FromSchema)]
pub struct RecordedToolInvocationResult {
    /// `None` when the command declares no result.
    pub result: Option<crate::schema::SchemaValue>,
}

/// A [`ToolInvocationOutput`] as the session of the invocation records it. The
/// `ToolResultContract` entry that the session entry names holds the schema of a success value.
/// Without such a value the two forms encode to the same schema value. The output streams keep
/// their field positions, because their registrations name these positions.
#[cfg(feature = "full")]
#[derive(Clone, Debug, golem_schema_derive::FromSchema)]
pub struct RecordedToolInvocationOutput {
    pub outcome: Result<RecordedToolInvocationResult, SerializableToolRpcError>,
    pub stdout: Option<golem_schema::schema::SchemaValueStream>,
    pub stderr: Option<golem_schema::schema::SchemaValueStream>,
}

#[cfg(feature = "full")]
impl RecordedToolInvocationOutput {
    /// The recorded form of `output` and the schema of its success.
    pub fn from_output(output: ToolInvocationOutput) -> (Self, Option<crate::schema::SchemaGraph>) {
        let (outcome, declared) = match output.outcome {
            Ok(SerializableToolInvocationResult { result }) => {
                let (declared, result) = result.map(|value| value.into_parts()).unzip();
                (Ok(RecordedToolInvocationResult { result }), declared)
            }
            Err(error) => (Err(error), None),
        };
        (
            Self {
                outcome,
                stdout: output.stdout,
                stderr: output.stderr,
            },
            declared,
        )
    }

    /// Whether the output is a success whose schema the record leaves out.
    pub fn has_declared_schema(&self) -> bool {
        matches!(
            self.outcome,
            Ok(RecordedToolInvocationResult { result: Some(_) })
        )
    }

    /// The typed output, with `declared` as the schema of a success.
    pub fn into_output(
        self,
        declared: Option<crate::schema::SchemaGraph>,
    ) -> Result<ToolInvocationOutput, String> {
        let outcome = match self.outcome {
            Ok(RecordedToolInvocationResult {
                result: Some(value),
            }) => Ok(SerializableToolInvocationResult {
                result: Some(Box::new(crate::schema::TypedSchemaValue::new(
                    declared.ok_or("recorded tool result has no declared schema")?,
                    value,
                ))),
            }),
            Ok(RecordedToolInvocationResult { result: None }) => {
                Ok(SerializableToolInvocationResult { result: None })
            }
            Err(error) => Err(error),
        };
        Ok(ToolInvocationOutput {
            outcome,
            stdout: self.stdout,
            stderr: self.stderr,
        })
    }
}

#[cfg(feature = "full")]
impl crate::schema::conversion::IntoSchema for RecordedToolInvocationOutput {
    fn type_id() -> crate::schema::TypeId {
        crate::schema::TypeId::new("golem.internal.RecordedToolInvocationOutput")
    }

    fn register_in(builder: &mut crate::schema::SchemaBuilder) -> crate::schema::SchemaType {
        use crate::schema::{NamedFieldType, SchemaType};
        let output = || SchemaType::option(SchemaType::stream(Some(SchemaType::u8())));
        SchemaType::record(vec![
            NamedFieldType {
                name: "outcome".into(),
                body: Result::<RecordedToolInvocationResult, SerializableToolRpcError>::register_in(
                    builder,
                ),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "stdout".into(),
                body: output(),
                metadata: Default::default(),
            },
            NamedFieldType {
                name: "stderr".into(),
                body: output(),
                metadata: Default::default(),
            },
        ])
    }

    fn to_value(&self) -> crate::schema::SchemaValue {
        crate::schema::SchemaValue::Record {
            fields: vec![
                self.outcome.to_value(),
                self.stdout.to_value(),
                self.stderr.to_value(),
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ToolBindingOwner {
    AgentType { agent_type_name: AgentTypeName },
    ComponentBaseline { component_id: ComponentId },
    Declaration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct DeployedRegisteredTool {
    pub type_id: crate::model::type_id::TypeId,
    pub name: ToolName,
    pub declaration_revision: ToolDeclarationRevision,
    pub deployment_revision: DeploymentRevision,
    pub release_id: Option<ToolReleaseId>,
    pub definition: Tool,
    pub source: ToolSource,
    pub owner_account_id: AccountId,
    pub owner_account_email: AccountEmail,
    pub metadata_version: String,
    pub metadata_digest: Hash,
}

impl From<RegisteredTool> for DeployedRegisteredTool {
    fn from(value: RegisteredTool) -> Self {
        let RegisteredTool {
            type_id,
            declaration_revision,
            registration: value,
        } = value;
        Self {
            type_id,
            name: value.name,
            declaration_revision,
            deployment_revision: value.deployment_revision,
            release_id: value.release_id,
            definition: value.definition,
            source: value.source,
            owner_account_id: value.owner_account_id,
            owner_account_email: value.owner_account_email,
            metadata_version: value.metadata_version,
            metadata_digest: value.metadata_digest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct ToolDeploymentState {
    pub deployment_revision: DeploymentRevision,
    pub registered_tools: BTreeMap<ToolName, RegisteredTool>,
    /// Caller reachability only. Configuration belongs to the declaration.
    pub tool_bindings: BTreeMap<ToolBindingOwner, BTreeSet<ToolName>>,
    pub mcp_imports: Vec<crate::base_model::mcp_import::McpImport>,
    pub tool_middleware_configuration:
        crate::base_model::tool_middleware::ToolMiddlewareConfiguration,
    pub registered_tool_middlewares: BTreeMap<
        crate::model::tool_middleware::ToolMiddlewareName,
        crate::model::tool_middleware::RegisteredToolMiddleware,
    >,
    pub tool_declaration_middleware_chains:
        BTreeMap<ToolName, crate::model::tool_middleware::CompiledToolDeclarationMiddlewareChain>,
}

#[cfg(feature = "full")]
impl ToolDeploymentState {
    /// Resolves declaration configuration independently of guest reachability.
    pub fn declaration_activation(
        &self,
        name: &ToolName,
        owner: &ToolBindingOwner,
    ) -> Result<Option<ToolActivationSnapshot>, String> {
        let Some(registered) = self.registered_tools.get(name) else {
            return Ok(None);
        };
        let registration = &registered.registration;
        if registration.name != *name
            || registration.deployment_revision != self.deployment_revision
        {
            return Err(format!("tool '{name}' does not belong to this deployment"));
        }
        let configuration = &registration.configuration.binding;
        if !configuration
            .secret_keys_revealable
            .is_subset_of(&configuration.secret_keys_readable)
        {
            return Err(format!(
                "tool '{name}' reveals secrets outside its readable scope"
            ));
        }
        let binding = CompiledToolBinding {
            deployment_revision: self.deployment_revision,
            release_id: registration.release_id,
            owner: owner.clone(),
            tool_name: name.clone(),
            version: registration.definition.version.clone(),
            metadata_version: registration.metadata_version.clone(),
            metadata_digest: registration.metadata_digest,
            account_id: registration.owner_account_id,
            account_email: registration.owner_account_email.clone(),
            parameters: configuration.parameters.clone(),
            config_keys_readable: configuration.config_keys_readable.clone(),
            secret_keys_readable: configuration.secret_keys_readable.clone(),
            secret_keys_revealable: configuration.secret_keys_revealable.clone(),
            filesystem_access: configuration.filesystem_access,
            source: registration.source.clone(),
            shell: registration.shell,
        };
        let middleware_chain = self
            .tool_declaration_middleware_chains
            .get(name)
            .ok_or_else(|| format!("tool '{name}' has no compiled declaration middleware chain"))?;
        let consistent = middleware_chain.deployment_revision == self.deployment_revision
            && middleware_chain.tool_name == *name
            && middleware_chain.occurrences.iter().all(|occurrence| {
                occurrence.middleware.deployment_revision == self.deployment_revision
                    && crate::model::tool_middleware::ToolMiddlewareName::try_from(
                        occurrence.middleware.definition.name.as_str(),
                    )
                    .ok()
                    .and_then(|name| self.registered_tool_middlewares.get(&name))
                        == Some(&occurrence.middleware)
                    && occurrence
                        .secret_keys_readable
                        .is_subset_of(&binding.secret_keys_readable)
                    && occurrence
                        .secret_keys_revealable
                        .is_subset_of(&binding.secret_keys_revealable)
                    && occurrence
                        .secret_keys_revealable
                        .is_subset_of(&occurrence.secret_keys_readable)
            });
        if !consistent {
            return Err(format!(
                "middleware for tool '{name}' does not describe this deployment"
            ));
        }
        let filesystem = filesystem_capability(
            binding.filesystem_access,
            &registration.configuration.provision,
            registration.definition.requires_filesystem,
        )?;
        Ok(Some(ToolActivationSnapshot {
            declaration_revision: registered.declaration_revision,
            registered_tool: registration.clone(),
            binding,
            filesystem,
            middleware_chain: Some(crate::model::tool_middleware::CompiledToolMiddlewareChain {
                deployment_revision: middleware_chain.deployment_revision,
                owner: owner.clone(),
                tool_name: middleware_chain.tool_name.clone(),
                effective_definition: middleware_chain.effective_definition.clone(),
                occurrences: middleware_chain.occurrences.clone(),
            }),
            mcp_import: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigKeyScope, SecretKeyScope, ToolName};
    use crate::model::agent_config::CanonicalAgentConfigPath;
    use crate::model::agent_secret::CanonicalAgentSecretPath;
    use std::collections::BTreeSet;
    use test_r::test;

    #[test]
    fn tool_name_uses_lower_kebab_case_identifier_grammar() {
        use crate::schema::conversion::{FromSchema, IntoSchema};
        use crate::schema::schema_value::SchemaValue;

        for valid in ["a", "grep", "git-client", "tool2", "a-2b"] {
            let name = ToolName::try_from(valid).unwrap();
            assert_eq!(name.as_str(), valid);
            assert_eq!(name.to_value(), SchemaValue::String(valid.to_string()));
            assert_eq!(ToolName::from_value(&name.to_value()).unwrap(), name);
        }

        for invalid in ["", "Grep", "git_client", "2tool", "tool-", "tool--x"] {
            assert!(
                ToolName::try_from(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
            assert!(ToolName::from_value(&SchemaValue::String(invalid.to_string())).is_err());
        }
        assert!(ToolName::from_value(&SchemaValue::U32(1)).is_err());
    }

    #[test]
    fn secret_key_scope_intersection_never_widens() {
        let a = CanonicalAgentSecretPath(vec!["a".to_string()]);
        let b = CanonicalAgentSecretPath(vec!["b".to_string()]);
        let left = SecretKeyScope::Keys(BTreeSet::from([a.clone(), b]));
        let right = SecretKeyScope::Keys(BTreeSet::from([a.clone()]));

        assert_eq!(
            left.intersection(&right),
            SecretKeyScope::Keys(BTreeSet::from([a.clone()]))
        );
        assert_eq!(left.intersection(&SecretKeyScope::All), left);
        assert!(left.contains(&a));
        assert!(!right.contains(&CanonicalAgentSecretPath(vec!["b".to_string()])));
        assert!(SecretKeyScope::All.contains(&CanonicalAgentSecretPath(vec!["c".to_string()])));
    }

    #[test]
    fn config_key_scope_intersection_allows_only_shared_keys() {
        let a = CanonicalAgentConfigPath(vec!["a".to_string()]);
        let b = CanonicalAgentConfigPath(vec!["b".to_string()]);
        let environment = ConfigKeyScope::Keys(BTreeSet::from([a.clone(), b]));
        let agent = ConfigKeyScope::Keys(BTreeSet::from([a.clone()]));

        let effective = environment.intersection(&agent);
        assert!(effective.contains(&a));
        assert!(!effective.contains(&CanonicalAgentConfigPath(vec!["b".to_string()])));
        assert_eq!(ConfigKeyScope::All.intersection(&agent), agent);
    }

    #[cfg(feature = "full")]
    mod activation {
        use crate::model::component::{InstalledPlugin, PluginPriority};
        use crate::model::entity::EntityInvocationPlanLayer;
        use crate::model::entity::FilesystemCapability;
        use crate::model::tool::{
            CompiledToolBinding, ToolActivationSnapshot, ToolBindingOwner, ToolFilesystemAccess,
            ToolProvisionConfig, ToolRegistration, ToolSource,
        };
        use crate::model::tool_middleware::{
            CompiledToolMiddlewareChain, CompiledToolMiddlewareOccurrence,
            RegisteredToolMiddleware, ToolMiddlewareSource,
        };
        use crate::schema::tool::{
            CommandNode, CommandTree, Tool, ToolMiddleware, ToolMiddlewareScope,
        };
        use crate::schema::{IntoTypedSchemaValue, SchemaGraph};
        use test_r::test;
        use uuid::Uuid;

        fn plugin(grant: u128, parameter: &str) -> InstalledPlugin {
            InstalledPlugin {
                installation_id: Uuid::from_u128(grant).into(),
                installation_name: format!("processor-{grant}"),
                environment_plugin_grant_id: Some(Uuid::from_u128(99).into()),
                priority: PluginPriority(0),
                parameters: [("destination".to_string(), parameter.to_string())].into(),
                plugin_registration_id: Some(Uuid::from_u128(100).into()),
                plugin_name: "processor".to_string(),
                plugin_version: "1.0.0".to_string(),
                oplog_processor_component_id: Some(Uuid::from_u128(101).into()),
                oplog_processor_component_revision: Some(1u64.try_into().unwrap()),
                installed_by: Uuid::from_u128(102).into(),
            }
        }

        fn snapshot(
            tool_plugins: Vec<InstalledPlugin>,
            middleware_plugins: Option<Vec<Vec<InstalledPlugin>>>,
        ) -> ToolActivationSnapshot {
            let definition = Tool {
                version: "1.0.0".to_string(),
                requires_filesystem: false,
                http_mount: None,
                commands: CommandTree {
                    nodes: vec![CommandNode {
                        name: "report".to_string(),
                        aliases: vec![],
                        doc: Default::default(),
                        http: None,
                        globals: Default::default(),
                        subcommands: vec![],
                        body: None,
                    }],
                },
                schema: SchemaGraph::empty(),
            };
            let source = ToolSource::Component {
                component_id: Uuid::from_u128(1).into(),
                component_revision: 5u64.try_into().unwrap(),
                component_name: "test:tool".try_into().unwrap(),
            };
            let binding = CompiledToolBinding {
                deployment_revision: 3u64.try_into().unwrap(),
                release_id: None,
                owner: ToolBindingOwner::ComponentBaseline {
                    component_id: Uuid::from_u128(1).into(),
                },
                tool_name: "report".try_into().unwrap(),
                version: definition.version.clone(),
                metadata_version: "0.1.0".to_string(),
                metadata_digest: Default::default(),
                account_id: Uuid::from_u128(2).into(),
                account_email: "owner@example.com".into(),
                parameters: crate::model::json::NormalizedJsonValue::new(serde_json::json!({})),
                config_keys_readable: Default::default(),
                secret_keys_readable: Default::default(),
                secret_keys_revealable: Default::default(),
                filesystem_access: ToolFilesystemAccess::Denied,
                source: source.clone(),
                shell: false,
            };
            let middleware_chain = middleware_plugins.map(|plugins| CompiledToolMiddlewareChain {
                deployment_revision: binding.deployment_revision,
                owner: binding.owner.clone(),
                tool_name: binding.tool_name.clone(),
                effective_definition: definition.clone(),
                occurrences: plugins
                    .into_iter()
                    .enumerate()
                    .map(|(index, plugins)| CompiledToolMiddlewareOccurrence {
                        middleware: RegisteredToolMiddleware {
                            deployment_revision: binding.deployment_revision,
                            release_id: None,
                            definition: ToolMiddleware {
                                name: "audit".to_string(),
                                version: "1.0.0".to_string(),
                                aliases: vec![],
                                doc: Default::default(),
                                scope: ToolMiddlewareScope::Universal,
                                skip_on_cache_hit: false,
                                parameter_schema: SchemaGraph::empty(),
                            },
                            provision: ToolProvisionConfig::default(),
                            source: ToolMiddlewareSource::Component {
                                component_id: Uuid::from_u128(3).into(),
                                component_revision: 7u64.try_into().unwrap(),
                                component_name: "test:audit".try_into().unwrap(),
                            },
                            owner_account_id: binding.account_id,
                            owner_account_email: binding.account_email.clone(),
                            metadata_version: "0.1.0".to_string(),
                            metadata_digest: Default::default(),
                        },
                        parameters: (index as u32).into_typed_schema_value().unwrap(),
                        provision: ToolProvisionConfig {
                            plugins,
                            ..Default::default()
                        },
                        config_keys_readable: Default::default(),
                        secret_keys_readable: Default::default(),
                        secret_keys_revealable: Default::default(),
                        filesystem_access: ToolFilesystemAccess::Denied,
                        expected_definition: None,
                        presented_definition: None,
                        next_effective_definition: definition.clone(),
                        compatibility: None,
                    })
                    .collect(),
            });
            ToolActivationSnapshot {
                declaration_revision: crate::model::tool::ToolDeclarationRevision::INITIAL,
                registered_tool: ToolRegistration {
                    name: binding.tool_name.clone(),
                    shell: false,
                    deployment_revision: binding.deployment_revision,
                    release_id: None,
                    definition,
                    configuration: crate::model::tool::ToolDeclarationConfig {
                        provision: ToolProvisionConfig {
                            plugins: tool_plugins,
                            ..Default::default()
                        },
                        binding: Default::default(),
                        initial_permissions: Default::default(),
                        tools: Default::default(),
                    },
                    source,
                    owner_account_id: binding.account_id,
                    owner_account_email: binding.account_email.clone(),
                    metadata_version: "0.1.0".to_string(),
                    metadata_digest: Default::default(),
                    initial_card: None,
                },
                binding,
                filesystem: FilesystemCapability::Incapable,
                middleware_chain,
                mcp_import: None,
            }
        }

        #[test]
        fn processor_plugins_follow_tool_then_middleware_occurrence_order() {
            let a = plugin(1, "a");
            let b = plugin(2, "b");
            let c = plugin(3, "c");
            let d = plugin(4, "d");
            let activation = snapshot(
                vec![a.clone(), b.clone()],
                Some(vec![vec![c.clone()], vec![d.clone()]]),
            );

            assert_eq!(
                activation.processor_plugins().cloned().collect::<Vec<_>>(),
                vec![a, b, c, d]
            );
        }

        #[test]
        fn runtime_plan_copies_the_cache_flag_of_each_middleware() {
            let mut activation = snapshot(vec![], Some(vec![vec![], vec![]]));
            activation.middleware_chain.as_mut().unwrap().occurrences[1]
                .middleware
                .definition
                .skip_on_cache_hit = true;

            let plan = activation.runtime_plan().unwrap();
            let flag = |position| match plan.layer(position).unwrap() {
                EntityInvocationPlanLayer::Middleware {
                    skip_on_cache_hit, ..
                } => Some(*skip_on_cache_hit),
                EntityInvocationPlanLayer::Tool { .. } => None,
            };
            assert_eq!([flag(0), flag(1), flag(2)], [Some(false), Some(true), None]);
        }

        #[test]
        fn processor_plugins_keep_first_descriptor_for_repeated_installations() {
            let a = plugin(1, "tool-first");
            let b = plugin(2, "tool-second");
            let c = plugin(3, "middleware-first");
            let d = plugin(4, "middleware-second");
            let activation = snapshot(
                vec![a.clone(), b.clone(), plugin(1, "tool-duplicate")],
                Some(vec![
                    vec![plugin(2, "middleware-conflict"), c.clone()],
                    vec![plugin(3, "later-occurrence-conflict"), d.clone()],
                ]),
            );

            assert_eq!(
                activation.processor_plugins().cloned().collect::<Vec<_>>(),
                vec![a, b, c, d]
            );
        }

        #[test]
        fn processor_plugins_allow_empty_tool_and_middleware_lists() {
            for middleware in [None, Some(vec![]), Some(vec![vec![], vec![]])] {
                assert_eq!(snapshot(vec![], middleware).processor_plugins().count(), 0);
            }
            let a = plugin(1, "tool-only");
            let c = plugin(3, "middleware-only");
            for middleware in [None, Some(vec![]), Some(vec![vec![], vec![]])] {
                assert_eq!(
                    snapshot(vec![a.clone()], middleware)
                        .processor_plugins()
                        .cloned()
                        .collect::<Vec<_>>(),
                    vec![a.clone()]
                );
            }
            assert_eq!(
                snapshot(vec![], Some(vec![vec![], vec![c.clone()]]))
                    .processor_plugins()
                    .cloned()
                    .collect::<Vec<_>>(),
                vec![c]
            );
        }
    }
}

#[cfg(all(test, feature = "full"))]
pub(crate) mod name_codec_tests {
    use super::{HostToolId, ToolName};
    use crate::base_model::deployment::DeploymentCreation;
    use crate::base_model::diff::Hash;
    use crate::base_model::environment_tool_grant::EnvironmentToolGrantCreation;
    use crate::base_model::tool::{RemoteToolDeployment, ToolProvisionConfig};
    use crate::base_model::tool_release::{ToolReleaseByCoordinates, ToolReleaseReference};
    use poem_openapi::types::{ParseFromJSON, ParseFromParameter, ToJSON, Type};
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use std::fmt::Debug;
    use test_r::test;

    pub(crate) const VALID: [&str; 5] = ["a", "grep", "git-client", "tool2", "a-2b"];
    pub(crate) const INVALID: [&str; 7] = [
        "",
        "Grep",
        "git_client",
        "2tool",
        "tool-",
        "tool--x",
        "Report/v2",
    ];

    /// poem (JSON, parameter) must accept exactly what serde accepts, and refuse with the
    /// text of the `TryFrom` rule.
    pub(crate) fn assert_poem_matches_serde<T>()
    where
        T: TryFrom<String, Error = String>
            + DeserializeOwned
            + ParseFromJSON
            + ParseFromParameter
            + Debug
            + PartialEq,
    {
        for v in VALID.iter().chain(INVALID.iter()) {
            let expected = T::try_from(v.to_string());
            let serde_result = serde_json::from_value::<T>(json!(v));
            assert_eq!(serde_result.is_ok(), expected.is_ok(), "serde on {v:?}");

            let from_json = T::parse_from_json(Some(json!(v)));
            let from_parameter = T::parse_from_parameter(v);
            let from_parameters = T::parse_from_parameters([v]);

            match &expected {
                Ok(value) => {
                    assert_eq!(&from_json.unwrap(), value, "json {v:?}");
                    assert_eq!(&from_parameter.unwrap(), value, "parameter {v:?}");
                    assert_eq!(&from_parameters.unwrap(), value, "parameters {v:?}");
                }
                Err(rule) => {
                    let json_error = from_json.expect_err(&format!("json accepted {v:?}"));
                    assert!(
                        json_error.into_message().contains(rule.as_str()),
                        "json message for {v:?}"
                    );
                    let parameter_error =
                        from_parameter.expect_err(&format!("parameter accepted {v:?}"));
                    assert!(
                        parameter_error.into_message().contains(rule.as_str()),
                        "parameter message for {v:?}"
                    );
                    assert!(from_parameters.is_err(), "parameters accepted {v:?}");
                }
            }
        }
    }

    /// Stored data from older versions may hold a name that breaks the rules. desert decodes
    /// the plain string bytes anyway and writes the same bytes back.
    pub(crate) fn assert_desert_decodes_stored_names_without_the_name_check<T>()
    where
        T: desert_rust::BinarySerializer + desert_rust::BinaryDeserializer,
    {
        for v in VALID.iter().chain(INVALID.iter()) {
            let bytes = desert_rust::serialize_to_byte_vec(&v.to_string()).unwrap();
            let decoded = desert_rust::deserialize::<T>(&bytes)
                .unwrap_or_else(|e| panic!("desert refused stored name {v:?}: {e}"));
            assert_eq!(desert_rust::serialize_to_byte_vec(&decoded).unwrap(), bytes);
        }
    }

    pub(crate) fn assert_schema_and_json_are_a_plain_string<T>()
    where
        T: TryFrom<String, Error = String> + Type + ToJSON + ParseFromJSON + Debug + PartialEq,
    {
        assert_eq!(T::name(), <String as Type>::name());
        assert_eq!(T::schema_ref(), <String as Type>::schema_ref());
        let value = T::try_from("report-v2".to_string()).unwrap();
        assert_eq!(value.to_json(), Some(json!("report-v2")));
        assert_eq!(T::parse_from_json(value.to_json()).unwrap(), value);
    }

    pub(crate) fn assert_desert_bytes_equal_string_bytes<T>()
    where
        T: TryFrom<String, Error = String>
            + Clone
            + Debug
            + PartialEq
            + desert_rust::BinarySerializer
            + desert_rust::BinaryDeserializer
            + 'static,
    {
        let a = T::try_from("report-v2".to_string()).unwrap();
        let b = T::try_from("grep".to_string()).unwrap();

        assert_eq!(
            desert_rust::serialize_to_byte_vec(&a).unwrap(),
            desert_rust::serialize_to_byte_vec(&"report-v2".to_string()).unwrap()
        );

        let names = vec![a.clone(), a.clone(), b.clone()];
        let strings = vec![
            "report-v2".to_string(),
            "report-v2".to_string(),
            "grep".to_string(),
        ];
        let bytes = desert_rust::serialize_to_byte_vec(&names).unwrap();
        assert_eq!(bytes, desert_rust::serialize_to_byte_vec(&strings).unwrap());
        assert_eq!(desert_rust::deserialize::<Vec<T>>(&bytes).unwrap(), names);
    }

    #[test]
    fn tool_name_poem_accepts_exactly_what_serde_accepts() {
        assert_poem_matches_serde::<ToolName>();
    }

    #[test]
    fn tool_name_desert_decodes_stored_names_without_the_name_check() {
        assert_desert_decodes_stored_names_without_the_name_check::<ToolName>();
    }

    #[test]
    fn tool_name_poem_schema_and_json_are_a_plain_string() {
        assert_schema_and_json_are_a_plain_string::<ToolName>();
    }

    #[test]
    fn tool_name_desert_bytes_equal_string_bytes() {
        assert_desert_bytes_equal_string_bytes::<ToolName>();
    }

    #[test]
    fn host_tool_id_poem_accepts_exactly_what_serde_accepts() {
        assert_poem_matches_serde::<HostToolId>();
    }

    #[test]
    fn host_tool_id_desert_decodes_stored_names_without_the_name_check() {
        assert_desert_decodes_stored_names_without_the_name_check::<HostToolId>();
    }

    #[test]
    fn host_tool_id_poem_schema_and_json_are_a_plain_string() {
        assert_schema_and_json_are_a_plain_string::<HostToolId>();
    }

    #[test]
    fn host_tool_id_desert_bytes_equal_string_bytes() {
        assert_desert_bytes_equal_string_bytes::<HostToolId>();
    }

    fn valid_deployment_body() -> Value {
        json!({
            "currentRevision": null,
            "expectedDeploymentHash": serde_json::to_value(Hash::default()).unwrap(),
            "version": "0.0.1",
            "agentSecretDefaults": [],
            "quotaResourceDefaults": [],
            "retryPolicyDefaults": []
        })
    }

    #[test]
    fn deploy_body_with_invalid_names_is_refused_by_poem_as_by_serde() {
        let control = valid_deployment_body();
        DeploymentCreation::parse_from_json(Some(control.clone())).expect("control body");
        serde_json::from_value::<DeploymentCreation>(control).expect("control body (serde)");

        let remote_tool = RemoteToolDeployment {
            name: ToolName::try_from("report-v2").unwrap(),
            release: ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
                account: "a@b.c".into(),
                name: ToolName::try_from("report-v2").unwrap(),
                version: "1.0.0".to_string(),
            }),
            configuration: crate::model::tool::ToolDeclarationConfig {
                provision: ToolProvisionConfig::default(),
                binding: Default::default(),
                initial_permissions: Default::default(),
                tools: Default::default(),
            },
            components: Default::default(),
            agents: Default::default(),
        };
        let mut remote_tool = serde_json::to_value(&remote_tool).unwrap();
        // The control entry with a valid name is accepted.
        let mut with_valid_remote_tool = valid_deployment_body();
        with_valid_remote_tool["remoteTools"] = json!([remote_tool.clone()]);
        DeploymentCreation::parse_from_json(Some(with_valid_remote_tool))
            .expect("remote tool control");
        remote_tool["name"] = json!("Report/v2");

        let cases = [
            ("publishTools", json!(["Report/v2"])),
            ("publishToolMiddlewares", json!(["Audit_Log"])),
            (
                "universalToolMiddlewares",
                json!([{"name": "Audit_Log", "parameters": {}}]),
            ),
            ("remoteTools", json!([remote_tool])),
        ];
        for (field, value) in cases {
            let mut body = valid_deployment_body();
            body[field] = value;
            assert!(
                serde_json::from_value::<DeploymentCreation>(body.clone()).is_err(),
                "serde accepted {field}"
            );
            assert!(
                DeploymentCreation::parse_from_json(Some(body)).is_err(),
                "poem accepted {field}"
            );
        }
    }

    #[test]
    fn grant_body_with_an_invalid_release_name_is_refused() {
        let grant = |name: &str| {
            let release = ToolReleaseReference::ByCoordinates(ToolReleaseByCoordinates {
                account: "a@b.c".into(),
                name: ToolName::try_from("report-v2").unwrap(),
                version: "1.0.0".to_string(),
            });
            let mut body = json!({ "release": release, "automatic": false });
            assert!(body.is_object());
            body["release"]["name"] = json!(name);
            body
        };
        assert!(EnvironmentToolGrantCreation::parse_from_json(Some(grant("report-v2"))).is_ok());
        assert!(EnvironmentToolGrantCreation::parse_from_json(Some(grant("Report/v2"))).is_err());
    }

    async fn multipart_field_parse(value: &str) -> poem_openapi::types::ParseResult<ToolName> {
        use poem::FromRequest;
        use poem_openapi::types::ParseFromMultipartField;

        let body = format!(
            "--b\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\n{value}\r\n--b--\r\n"
        );
        let request = poem::Request::builder()
            .content_type("multipart/form-data; boundary=b")
            .body(body);
        let (request, mut body) = request.split();
        let mut multipart = poem::web::Multipart::from_request(&request, &mut body)
            .await
            .unwrap();
        let field = multipart.next_field().await.unwrap();
        ToolName::parse_from_multipart(field).await
    }

    #[test]
    async fn tool_name_multipart_field_is_checked_like_serde() {
        assert_eq!(
            multipart_field_parse("report-v2").await.unwrap(),
            ToolName::try_from("report-v2").unwrap()
        );
        let rule = ToolName::try_from("Report/v2").unwrap_err();
        let error = multipart_field_parse("Report/v2").await.unwrap_err();
        assert!(error.into_message().contains(rule.as_str()));
    }
}

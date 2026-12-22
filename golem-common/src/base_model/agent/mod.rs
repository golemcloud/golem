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

use crate::base_model::AgentId;
use crate::base_model::account::{AccountEmail, AccountId};
use crate::base_model::application::ApplicationId;
use crate::base_model::auth::TokenId;
use crate::base_model::authority::CardTokenId;
use crate::base_model::caller::Pair;
use crate::base_model::card::v2::{CardId, LimitTarget};
use crate::base_model::component::{ComponentId, ComponentRevision};
use crate::base_model::component_metadata::OplogProcessorConfigDeclaration;
use crate::base_model::deployment::{CurrentDeploymentRevision, DeploymentRevision};
use crate::base_model::diff::Hash as DiffHash;
use crate::base_model::environment::EnvironmentId;
use crate::schema::AgentTypeSchema;
use crate::schema::tool::{Tool, ToolMiddleware};
use golem_schema::Empty;
pub use golem_schema::http::{
    DurableStreamInputSlotSource, DurableStreamOutputSlotSource, DurableStreamRouteLoadOptions,
    DurableStreamRouteOptions, DurableStreamSlotOptions, DurableStreamSlotSource, HttpRouteMode,
};
use golem_schema::http::{FileMapping, FileResponseHeader, HeaderVariable, QueryVariable};
use golem_schema_derive::{FromSchema, IntoSchema};
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};
use std::str::FromStr;
use uuid::Uuid;

/// Agent, tool, and middleware metadata discovered in a single component
/// instantiation. A list is empty when its discovery interface is absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtractedComponentMetadata {
    pub agent_types: Vec<AgentTypeSchema>,
    pub tools: Vec<Tool>,
    pub tool_middlewares: Vec<ToolMiddleware>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oplog_processor_config: Option<OplogProcessorConfigDeclaration>,
}

/// Authoritative kind of an execution owner.
///
/// This is persisted at creation time. Standalone tools have a registered tool type tag;
/// oplog processors use the reserved type tag.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[cfg_attr(feature = "full", oai(rename_all = "kebab-case"))]
#[serde(rename_all = "kebab-case")]
pub enum OwnerKind {
    #[default]
    ComponentAgent,
    OplogProcessor,
    StandaloneTool,
}

/// How an agent came to exist.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(poem_openapi::Enum))]
#[cfg_attr(feature = "full", oai(rename_all = "kebab-case"))]
#[serde(rename_all = "kebab-case")]
pub enum AgentOrigin {
    /// A keyed agent, created by an upsert or a keyed create. Upserts of its key reach it.
    Keyed,
    /// Created without a key. Only its ID reaches it. Ephemeral agents and owners without an
    /// agent type have this origin too.
    Created,
    /// A fork of another agent. It has no key.
    Forked,
}

impl Display for AgentOrigin {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keyed => write!(f, "keyed"),
            Self::Created => write!(f, "created"),
            Self::Forked => write!(f, "forked"),
        }
    }
}

impl TryFrom<i32> for AgentOrigin {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Keyed),
            1 => Ok(Self::Created),
            2 => Ok(Self::Forked),
            _ => Err(format!("unknown agent origin: {value}")),
        }
    }
}

impl From<AgentOrigin> for i32 {
    fn from(value: AgentOrigin) -> Self {
        match value {
            AgentOrigin::Keyed => 0,
            AgentOrigin::Created => 1,
            AgentOrigin::Forked => 2,
        }
    }
}

impl OwnerKind {
    /// Component agents and standalone tools have their type's tag.
    pub fn validate_agent_id(self, agent_id: &AgentId) -> Result<(), String> {
        if !agent_id.is_issued() {
            return Err(format!("{agent_id} is not a version 8 agent ID"));
        }
        let reserved = agent_id.type_tag() == crate::base_model::RESERVED_TYPE_TAG;
        match self {
            Self::ComponentAgent | Self::StandaloneTool if reserved => Err(format!(
                "a {self:?} owner cannot have the reserved type tag"
            )),
            Self::OplogProcessor if !reserved => Err(format!(
                "a {self:?} owner must have the reserved type tag, got {agent_id}"
            )),
            _ => Ok(()),
        }
    }
}

impl TryFrom<i32> for OwnerKind {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::ComponentAgent),
            1 => Ok(Self::OplogProcessor),
            2 => Ok(Self::StandaloneTool),
            _ => Err(format!("unknown owner kind: {value}")),
        }
    }
}

impl From<OwnerKind> for i32 {
    fn from(value: OwnerKind) -> Self {
        match value {
            OwnerKind::ComponentAgent => 0,
            OwnerKind::OplogProcessor => 1,
            OwnerKind::StandaloneTool => 2,
        }
    }
}

/// Content hash of an agent file. All files with identical content share the same hash.
#[derive(Copy, Debug, Clone, PartialEq, Eq, std::hash::Hash, Serialize, Deserialize)]
pub struct AgentFileContentHash(pub DiffHash);

impl std::fmt::Display for AgentFileContentHash {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct InitialAgentFileUpload {
    pub content_hash: AgentFileContentHash,
    pub size: u64,
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for AgentFileContentHash {
    fn serialize<Output: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        let bytes: [u8; 32] = *self.0.as_blake3_hash().as_bytes();
        desert_rust::BinarySerializer::serialize(&bytes, context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for AgentFileContentHash {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let bytes = <[u8; 32] as desert_rust::BinaryDeserializer>::deserialize(context)?;
        Ok(AgentFileContentHash(DiffHash::new(
            blake3::Hash::from_bytes(bytes),
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct RegisteredAgentTypeImplementer {
    pub component_id: ComponentId,
    pub component_revision: ComponentRevision,
    pub component_name: String,
    pub account_id: AccountId,
    pub account_email: AccountEmail,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct RegisteredAgentType {
    pub type_id: crate::model::type_id::TypeId,
    pub agent_type: AgentTypeSchema,
    pub implemented_by: RegisteredAgentTypeImplementer,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
/// RegisteredAgentType with deployment specific information
/// Deployment related information can only be safely used if it is information of the _currently deployed_ component revision.
pub struct DeployedRegisteredAgentType {
    pub type_id: crate::model::type_id::TypeId,
    pub agent_type: AgentTypeSchema,
    pub implemented_by: RegisteredAgentTypeImplementer,
    pub webhook_prefix_authority_and_path: Option<String>,
}

impl From<DeployedRegisteredAgentType> for RegisteredAgentType {
    fn from(value: DeployedRegisteredAgentType) -> Self {
        Self {
            type_id: value.type_id,
            agent_type: value.agent_type,
            implemented_by: value.implemented_by,
        }
    }
}

/// Result of resolving an agent type by names, bundling the agent type
/// with the environment it belongs to.
#[derive(Clone)]
pub struct ResolvedAgentType {
    pub registered_agent_type: RegisteredAgentType,
    pub environment_id: EnvironmentId,
    pub deployment_revision: DeploymentRevision,
    // Present only when resolving at the current deployment (no explicit deployment
    // revision requested).
    pub current_deployment_revision: Option<CurrentDeploymentRevision>,
}

/// Event received from the registry service when any registry state changes.
#[derive(Debug, Clone, PartialEq)]
pub enum RegistryInvalidationEvent {
    /// A deployment changed for an environment.
    DeploymentChanged {
        event_id: u64,
        environment_id: EnvironmentId,
        deployment_revision: DeploymentRevision,
        current_deployment_revision: CurrentDeploymentRevision,
    },
    /// Domain registrations changed (created/deleted).
    DomainRegistrationChanged {
        event_id: u64,
        environment_id: EnvironmentId,
        domains: Vec<String>,
    },
    /// An account's tokens were invalidated.
    AccountTokensInvalidated {
        event_id: u64,
        account_id: AccountId,
    },
    /// Environment sharing permissions changed.
    EnvironmentPermissionsChanged {
        event_id: u64,
        environment_id: EnvironmentId,
        grantee_account_id: AccountId,
    },
    /// A security scheme was created, updated, or deleted.
    SecuritySchemeChanged {
        event_id: u64,
        environment_id: EnvironmentId,
    },
    /// An environment retry policy was created, updated, or deleted.
    RetryPolicyChanged {
        event_id: u64,
        environment_id: EnvironmentId,
    },
    /// A resource definition was created, updated, or deleted.
    ResourceDefinitionChanged {
        event_id: u64,
        environment_id: EnvironmentId,
        resource_definition_id: crate::base_model::quota::ResourceDefinitionId,
        resource_name: crate::base_model::quota::ResourceName,
    },
    /// An agent secret was created, updated, or deleted.
    AgentSecretChanged {
        event_id: u64,
        environment_id: EnvironmentId,
    },
    /// An application was deleted. Subscribers should flush any cache entries
    /// keyed on the application's name so that a subsequent same-name recreation
    /// resolves through a fresh lookup rather than returning stale identifiers
    /// for the now-orphaned environments/components.
    ApplicationDeleted {
        event_id: u64,
        application_id: ApplicationId,
        account_id: AccountId,
        /// Human-readable application name (matches AgentResolutionCache key).
        app_name: String,
        /// All non-deleted environment UUIDs under this application at deletion time.
        environment_ids: Vec<EnvironmentId>,
    },
    /// An environment was deleted. Subscribers should flush any cache entries
    /// scoped to this environment so that a same-name recreation does not serve
    /// stale resolutions pointing at the deleted environment's components.
    EnvironmentDeleted {
        event_id: u64,
        environment_id: EnvironmentId,
        /// Human-readable application name (matches AgentResolutionCache key).
        app_name: String,
        /// Human-readable environment name (matches AgentResolutionCache key).
        env_name: String,
    },
    /// A permission card was revoked or deleted.
    CardRevoked { event_id: u64, card_ids: Vec<Uuid> },
    /// The account's tree node changed: its segment, display name or lifecycle.
    AccountChanged {
        event_id: u64,
        account_id: AccountId,
    },
    /// A stored card was installed in a holder's wallet.
    WalletCardInstalled {
        event_id: u64,
        holder: Pair,
        card_id: CardId,
    },
    /// A card was removed from a holder's wallet.
    WalletCardUninstalled {
        event_id: u64,
        holder: Pair,
        card_id: CardId,
    },
    /// A card was revoked. Its descendants end with it.
    CardTombstoned { event_id: u64, card_id: CardId },
    /// A card token was revoked.
    CardTokenRevoked {
        event_id: u64,
        token_id: CardTokenId,
    },
    /// One API token of an account was revoked.
    AccountTokenRevoked {
        event_id: u64,
        account_id: AccountId,
        token_id: TokenId,
    },
    /// The card limit of a target was replaced.
    CardLimitChanged { event_id: u64, target: LimitTarget },
    /// Declared initial cards changed. Declarations have no card IDs, so a subscriber drops every
    /// cache entry derived from a declaration.
    CardDeclarationsChanged { event_id: u64 },
}

impl RegistryInvalidationEvent {
    pub fn event_id(&self) -> u64 {
        match self {
            Self::DeploymentChanged { event_id, .. } => *event_id,
            Self::DomainRegistrationChanged { event_id, .. } => *event_id,
            Self::AccountTokensInvalidated { event_id, .. } => *event_id,
            Self::EnvironmentPermissionsChanged { event_id, .. } => *event_id,
            Self::SecuritySchemeChanged { event_id, .. } => *event_id,
            Self::RetryPolicyChanged { event_id, .. } => *event_id,
            Self::ResourceDefinitionChanged { event_id, .. } => *event_id,
            Self::AgentSecretChanged { event_id, .. } => *event_id,
            Self::ApplicationDeleted { event_id, .. } => *event_id,
            Self::EnvironmentDeleted { event_id, .. } => *event_id,
            Self::CardRevoked { event_id, .. } => *event_id,
            Self::AccountChanged { event_id, .. } => *event_id,
            Self::WalletCardInstalled { event_id, .. } => *event_id,
            Self::WalletCardUninstalled { event_id, .. } => *event_id,
            Self::CardTombstoned { event_id, .. } => *event_id,
            Self::CardTokenRevoked { event_id, .. } => *event_id,
            Self::AccountTokenRevoked { event_id, .. } => *event_id,
            Self::CardLimitChanged { event_id, .. } => *event_id,
            Self::CardDeclarationsChanged { event_id } => *event_id,
        }
    }
}

#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    IntoSchema,
    FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[repr(i32)]
pub enum AgentMode {
    Durable = 0,
    Ephemeral = 1,
}

impl Display for AgentMode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentMode::Durable => write!(f, "Durable"),
            AgentMode::Ephemeral => write!(f, "Ephemeral"),
        }
    }
}

impl FromStr for AgentMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "durable" => Ok(AgentMode::Durable),
            "ephemeral" => Ok(AgentMode::Ephemeral),
            _ => Err(format!("Unknown agent mode: {s}")),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentInvocationMode {
    Await,
    Schedule,
    Lookup,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct BinaryType {
    pub mime_type: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct TextDescriptor {
    pub restrictions: Option<Vec<TextType>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct TextType {
    pub language_code: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct Url {
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct TextSource {
    pub data: String,
    pub text_type: Option<TextType>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum TextReference {
    Url(Url),
    Inline(TextSource),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct BinaryDescriptor {
    pub restrictions: Option<Vec<BinaryType>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct BinarySource {
    pub data: Vec<u8>,
    pub binary_type: BinaryType,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum BinaryReference {
    Url(Url),
    Inline(BinarySource),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ReadOnlyConfig {
    pub cache_policy: CachePolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum CachePolicy {
    NoCache(Empty),
    UntilWrite(Empty),
    Ttl(CachePolicyTtl),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct CachePolicyTtl {
    pub duration_nanos: u64,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Deserialize,
    Serialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(
    feature = "full",
    derive(poem_openapi::NewType, desert_rust::BinaryCodec)
)]
#[repr(transparent)]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct AgentTypeName(pub String);

impl Display for AgentTypeName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for AgentTypeName {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_string()))
    }
}

impl AgentTypeName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
/// The A2A handler declaration of an agent type.
pub struct A2aDetails {
    /// Name of the method that handles A2A messages.
    pub handler: String,
    /// Media types the handler accepts. Empty when not declared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "full", oai(default))]
    pub accepts: Vec<String>,
    /// Media types the handler produces. Empty when not declared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "full", oai(default))]
    pub produces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "full", oai(default))]
    pub skills: Vec<A2aSkill>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
/// One skill listed on the agent type's A2A Agent Card.
pub struct A2aSkill {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "full", oai(default))]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "full", oai(default))]
    pub examples: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct HttpMountDetails {
    pub path_prefix: Vec<PathSegment>,
    pub auth_details: Option<AgentHttpAuthDetails>,
    pub phantom_agent: bool,
    pub agent_id_binding: Option<AgentIdBinding>,
    pub create_route: Option<Vec<PathSegment>>,
    pub cors_options: CorsOptions,
    pub webhook_suffix: Vec<PathSegment>,
    pub static_bindings: Vec<FileMapping>,
    pub filesystem_bindings: Vec<FileMapping>,
    pub file_response_headers: Vec<FileResponseHeader>,
    /// The name of a parameterless router method that returns the OpenAPI document as a string.
    pub openapi_provider_method: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "type")]
pub enum AgentIdBinding {
    Path(AgentIdBindingDetails),
    Query(AgentIdBindingDetails),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct AgentIdBindingDetails {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct HttpEndpointDetails {
    pub http_method: HttpMethod,
    pub path_suffix: Vec<PathSegment>,
    pub header_vars: Vec<HeaderVariable>,
    pub query_vars: Vec<QueryVariable>,
    pub auth_details: Option<AgentHttpAuthDetails>,
    pub cors_options: CorsOptions,
    pub mode: Option<HttpRouteMode>,
    pub durable_streams: Option<DurableStreamRouteOptions>,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    IntoSchema,
    FromSchema,
)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename = "AgentHttpMethod", tag = "type", content = "value")]
pub enum HttpMethod {
    Method(golem_schema::http::HttpMethod),
    Any(Empty),
}

#[cfg(feature = "full")]
impl TryFrom<HttpMethod> for http::Method {
    type Error = anyhow::Error;

    fn try_from(value: HttpMethod) -> Result<Self, Self::Error> {
        match value {
            HttpMethod::Method(method) => Ok(method.try_into()?),
            HttpMethod::Any(_) => {
                anyhow::bail!("Any is a route matcher, not an HTTP request method")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct CorsOptions {
    pub allowed_patterns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, golem_schema_derive::PoemSchema)
)]
#[serde(rename = "AgentPathSegment", tag = "type", content = "value")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PathSegment {
    Segment(golem_schema::http::PathSegment),
    SystemVariable(SystemVariableSegment),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct SystemVariableSegment {
    pub value: SystemVariable,
}

#[derive(
    Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
pub enum SystemVariable {
    AgentType,
    AgentVersion,
}

impl Display for SystemVariable {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            SystemVariable::AgentType => "AgentType",
            SystemVariable::AgentVersion => "AgentVersion",
        };
        write!(f, "{s}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum Snapshotting {
    Disabled(Empty),
    Enabled(SnapshottingConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(
    feature = "full",
    oai(discriminator_name = "configType", one_of = true)
)]
#[serde(tag = "configType")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum SnapshottingConfig {
    Default(Empty),
    Periodic(SnapshottingPeriodic),
    EveryNInvocation(SnapshottingEveryNInvocation),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct SnapshottingPeriodic {
    pub duration_nanos: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct SnapshottingEveryNInvocation {
    pub count: u16,
}

#[derive(
    Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[repr(i32)]
pub enum AgentConfigSource {
    Local = 0,
    Secret = 1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct AgentHttpAuthDetails {
    pub required: bool,
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use super::*;
    use crate::schema::agent::{
        AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, OutputSchema,
    };
    use crate::schema::graph::SchemaGraph;

    #[test]
    fn deserializes_component_metadata_object() {
        let metadata: ExtractedComponentMetadata =
            serde_json::from_str(r#"{"agentTypes": [], "tools": [], "toolMiddlewares": []}"#)
                .unwrap();
        assert!(metadata.agent_types.is_empty());
        assert!(metadata.tools.is_empty());
        assert!(metadata.tool_middlewares.is_empty());
    }

    #[test]
    fn rejects_incomplete_component_metadata() {
        assert!(
            serde_json::from_str::<ExtractedComponentMetadata>(r#"{"agentTypes": []}"#).is_err()
        );
    }

    #[test]
    fn rejects_agent_type_array() {
        assert!(serde_json::from_str::<ExtractedComponentMetadata>("[]").is_err());
    }

    #[test]
    fn rejects_empty_object() {
        assert!(serde_json::from_str::<ExtractedComponentMetadata>("{}").is_err());
    }

    #[test]
    fn rejects_object_with_wrong_field_casing() {
        assert!(
            serde_json::from_str::<ExtractedComponentMetadata>(r#"{"agent_types": []}"#).is_err()
        );
    }

    #[test]
    fn serializes_as_camel_case_object() {
        let metadata = ExtractedComponentMetadata {
            agent_types: Vec::new(),
            tools: Vec::new(),
            tool_middlewares: Vec::new(),
            oplog_processor_config: None,
        };
        assert_eq!(
            serde_json::to_string(&metadata).unwrap(),
            r#"{"agentTypes":[],"tools":[],"toolMiddlewares":[]}"#
        );
    }

    fn mock_method(name: &str, read_only: Option<ReadOnlyConfig>) -> AgentMethodSchema {
        AgentMethodSchema {
            name: name.to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(Vec::new()),
            output_schema: OutputSchema::Unit,
            http_endpoint: Vec::new(),
            read_only,
        }
    }

    fn mock_agent_type(mode: AgentMode, methods: Vec<AgentMethodSchema>) -> AgentTypeSchema {
        AgentTypeSchema {
            type_name: AgentTypeName("Test".to_string()),
            kind: crate::schema::agent::AgentTypeKind::Regular,
            description: String::new(),
            source_language: String::new(),
            schema: SchemaGraph::empty(),
            constructor: AgentConstructorSchema {
                name: None,
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::Parameters(Vec::new()),
            },
            methods,
            dependencies: Vec::new(),
            mode,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config: Vec::new(),
            a2a: None,
        }
    }

    #[test]
    fn validate_accepts_durable_agent_with_read_only_methods() {
        let agent = mock_agent_type(
            AgentMode::Durable,
            vec![mock_method(
                "get",
                Some(ReadOnlyConfig {
                    cache_policy: CachePolicy::UntilWrite(Empty {}),
                }),
            )],
        );
        assert!(agent.validate().is_ok());
    }

    #[test]
    fn validate_accepts_ephemeral_agent_without_read_only_methods() {
        let agent = mock_agent_type(AgentMode::Ephemeral, vec![mock_method("do", None)]);
        assert!(agent.validate().is_ok());
    }

    #[test]
    fn validate_rejects_ephemeral_agent_with_read_only_method() {
        let agent = mock_agent_type(
            AgentMode::Ephemeral,
            vec![mock_method(
                "get",
                Some(ReadOnlyConfig {
                    cache_policy: CachePolicy::UntilWrite(Empty {}),
                }),
            )],
        );
        let result = agent.validate();
        assert!(result.is_err());
        let msg = result.unwrap_err();
        assert!(msg.contains("ephemeral"));
        assert!(msg.contains("read-only"));
        assert!(msg.contains("Test"));
        assert!(msg.contains("get"));
    }

    #[test]
    fn validate_rejects_ephemeral_agent_with_enabled_snapshotting() {
        for config in [
            SnapshottingConfig::Default(Empty {}),
            SnapshottingConfig::Periodic(SnapshottingPeriodic {
                duration_nanos: 1_000_000_000,
            }),
            SnapshottingConfig::EveryNInvocation(SnapshottingEveryNInvocation { count: 5 }),
        ] {
            let agent = AgentTypeSchema {
                snapshotting: Snapshotting::Enabled(config.clone()),
                ..mock_agent_type(AgentMode::Ephemeral, vec![mock_method("do", None)])
            };
            let msg = agent
                .validate()
                .expect_err("ephemeral agents with snapshotting must be rejected");
            assert!(
                msg.contains("Agent type 'Test' is ephemeral"),
                "{config:?}: {msg}"
            );
            assert!(msg.contains("snapshot"), "{config:?}: {msg}");
        }
    }

    #[test]
    fn validate_accepts_durable_agent_with_enabled_snapshotting() {
        let agent = AgentTypeSchema {
            snapshotting: Snapshotting::Enabled(SnapshottingConfig::Default(Empty {})),
            ..mock_agent_type(AgentMode::Durable, vec![mock_method("do", None)])
        };
        assert!(agent.validate().is_ok());
    }

    // -----------------------------------------------------------------------
    // Read-only / cache-policy codec round-trip (issue #3393)
    //
    // Read-only metadata is carried inside `AgentMethodSchema.read_only` and
    // uses every cache-policy variant. The same `AgentMethodSchema` value must
    // travel unchanged through every codec we expose: `serde`, `desert_rust`
    // (BinaryCodec), and `poem_openapi`.
    //
    // Also covers the schema-migration case: a payload without the `read_only`
    // field must deserialize with `read_only == None`.
    // -----------------------------------------------------------------------

    fn all_cache_policies() -> Vec<CachePolicy> {
        vec![
            CachePolicy::NoCache(Empty {}),
            CachePolicy::UntilWrite(Empty {}),
            CachePolicy::Ttl(CachePolicyTtl {
                duration_nanos: 1_234_567,
            }),
        ]
    }

    fn all_read_only_methods() -> Vec<AgentMethodSchema> {
        let mut out = vec![mock_method("not-read-only", None)];
        for policy in all_cache_policies() {
            out.push(mock_method(
                "ro",
                Some(ReadOnlyConfig {
                    cache_policy: policy.clone(),
                }),
            ));
        }
        out
    }

    #[test]
    fn agent_method_read_only_roundtrips_through_serde_json() {
        for method in all_read_only_methods() {
            let json = serde_json::to_string(&method).expect("serde_json::to_string");
            let back: AgentMethodSchema =
                serde_json::from_str(&json).expect("serde_json::from_str");
            assert_eq!(back, method, "serde JSON round-trip mismatch");
        }
    }

    #[test]
    fn agent_method_read_only_roundtrips_through_desert() {
        for method in all_read_only_methods() {
            let bytes =
                desert_rust::serialize_to_byte_vec(&method).expect("desert_rust serialization");
            let back: AgentMethodSchema =
                desert_rust::deserialize(&bytes).expect("desert_rust deserialization");
            assert_eq!(back, method, "desert (BinaryCodec) round-trip mismatch");
        }
    }

    #[test]
    fn agent_method_read_only_roundtrips_through_poem_openapi() {
        use poem_openapi::types::{ParseFromJSON, ToJSON};

        for method in all_read_only_methods() {
            let json = ToJSON::to_json(&method);
            let back = <AgentMethodSchema as ParseFromJSON>::parse_from_json(json)
                .expect("poem_openapi parse_from_json");
            assert_eq!(back, method, "poem_openapi round-trip mismatch");
        }
    }

    /// A payload missing the `read_only` field must deserialize with
    /// `read_only == None`, verifying the `#[serde(default)]` and
    /// `desert(evolution)` contracts.
    #[test]
    fn agent_method_without_read_only_field_defaults_to_none_via_serde() {
        let method = mock_method("legacy", None);
        let mut json = serde_json::to_value(&method).expect("to_value");
        json.as_object_mut().unwrap().remove("read_only");
        json.as_object_mut().unwrap().remove("readOnly");
        let back: AgentMethodSchema =
            serde_json::from_value(json).expect("payload without read_only must deserialize");
        assert_eq!(back.name, "legacy");
        assert!(
            back.read_only.is_none(),
            "missing read_only field must default to None"
        );
    }

    fn durable_stream_endpoints() -> Vec<HttpEndpointDetails> {
        let base = HttpEndpointDetails {
            http_method: HttpMethod::Method(golem_schema::http::HttpMethod::Post(
                Default::default(),
            )),
            path_suffix: Vec::new(),
            header_vars: Vec::new(),
            query_vars: Vec::new(),
            auth_details: None,
            cors_options: CorsOptions {
                allowed_patterns: Vec::new(),
            },
            mode: None,
            durable_streams: None,
        };

        vec![
            base.clone(),
            HttpEndpointDetails {
                durable_streams: Some(DurableStreamRouteOptions {
                    slots: Vec::new(),
                    load: Some(DurableStreamRouteLoadOptions {
                        max_concurrent_readers_per_stream: None,
                        max_append_requests_per_second_per_stream: None,
                    }),
                }),
                ..base.clone()
            },
            HttpEndpointDetails {
                durable_streams: Some(DurableStreamRouteOptions {
                    slots: vec![
                        DurableStreamSlotOptions {
                            source: DurableStreamSlotSource::Input(DurableStreamInputSlotSource {
                                name: "events".to_string(),
                            }),
                            name: Some("messages".to_string()),
                            content_type: None,
                        },
                        DurableStreamSlotOptions {
                            source: DurableStreamSlotSource::Output(
                                DurableStreamOutputSlotSource {
                                    name: "$result".to_string(),
                                },
                            ),
                            name: None,
                            content_type: Some("application/octet-stream".to_string()),
                        },
                    ],
                    load: Some(DurableStreamRouteLoadOptions {
                        max_concurrent_readers_per_stream: Some(8),
                        max_append_requests_per_second_per_stream: Some(25),
                    }),
                }),
                ..base
            },
        ]
    }

    #[test]
    fn durable_stream_endpoint_roundtrips_through_all_codecs() {
        use poem_openapi::types::{ParseFromJSON, ToJSON};

        for endpoint in durable_stream_endpoints() {
            let serde_json = serde_json::to_value(&endpoint).expect("serde serialization");
            let from_poem =
                <HttpEndpointDetails as ParseFromJSON>::parse_from_json(Some(serde_json.clone()))
                    .expect("Poem parsing of Serde JSON");
            assert_eq!(from_poem, endpoint);

            let poem_json = ToJSON::to_json(&endpoint).expect("Poem serialization");
            let from_serde: HttpEndpointDetails =
                serde_json::from_value(poem_json).expect("Serde parsing of Poem JSON");
            assert_eq!(from_serde, endpoint);

            let bytes =
                desert_rust::serialize_to_byte_vec(&endpoint).expect("desert serialization");
            let from_desert: HttpEndpointDetails =
                desert_rust::deserialize(&bytes).expect("desert deserialization");
            assert_eq!(from_desert, endpoint);
        }
    }
}

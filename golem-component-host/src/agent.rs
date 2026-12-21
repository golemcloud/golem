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

//! Round-trip conversion between the recursive in-memory agent schema types in
//! [`golem_common::schema::agent`] and the flat, index-based `golem:agent/common@2.0.0` wire bindings
//! re-exported here as [`wire`].
//!
//! The agent wire form carries one [`wire::SchemaGraph`](golem_schema::schema::wit::wire::SchemaGraph)
//! per agent type (and per dependency). The constructor / method / config
//! schema roots are `type-node-index` values into that shared graph. The
//! conversion uses [`GraphEncoder`] / [`GraphDecoder`] to fold the recursive
//! [`golem_schema::schema::SchemaType`] roots into (and out of) that single flat pool.
//!
//! Non-schema structural fields (HTTP mount / endpoints, snapshotting,
//! principals, …) are converted between the `base_model` representation and
//! the wire bindings by the `From` impls below.

use golem_common::base_model::agent::AgentTypeName;
use golem_common::base_model::agent::{
    A2aDetails, A2aSkill, AgentConfigSource, AgentHttpAuthDetails, AgentIdBinding,
    AgentIdBindingDetails, AgentMode, CachePolicy, CachePolicyTtl, CorsOptions,
    EnabledSnapshotting, HttpEndpointDetails, HttpMethod, HttpMountDetails, PathSegment,
    ReadOnlyConfig, SnapshotKind, Snapshotting, SnapshottingConfig, SnapshottingEveryNInvocation,
    SnapshottingPeriodic, SystemVariable, SystemVariableSegment,
};
use golem_common::base_model::caller::{
    AccountAuthentication, AccountPrincipal, AgentPrincipal, Caller, Claims, GolemSubject, Pair,
    Principal, PrincipalRef, TokenProvenance, ToolPrincipal, UserPrincipal, agent_subject_uuid,
};
use golem_common::base_model::environment::EnvironmentId;
use golem_common::base_model::tool::ToolName;
use golem_common::schema::agent::{
    AgentConfigDeclarationSchema, AgentConstructorSchema, AgentDependencySchema, AgentMethodSchema,
    AgentTypeKind, AgentTypeSchema, FieldSource, InputSchema, NamedField, OutputSchema,
    RegisteredAgentTypeSchema,
};
use golem_common::schema::graph::SchemaGraph;
use golem_schema::Empty;
use golem_schema::schema::wit::{
    DecodeError, EncodeError, GraphDecoder, GraphEncoder, decode_metadata, decode_typed,
    decode_value, encode_metadata, encode_typed, encode_value,
};

/// Generated `golem:agent/common@2.0.0` types used as the wire shape.
pub use super::bindings::golem::agent::common as wire;

use golem_common::base_model::account::AccountId;
use golem_common::base_model::card::CardId;
use golem_common::base_model::component::ComponentId;
use golem_common::base_model::{AgentFingerprint, AgentId, OplogIndex, PromiseId, Timestamp};
use golem_schema::schema::wit::wire as core_wire;
use std::str::FromStr;

pub fn encode_card_id(id: CardId) -> core_wire::CardId {
    id.0.into()
}

pub fn encode_component_id(id: ComponentId) -> core_wire::ComponentId {
    core_wire::ComponentId { uuid: id.0.into() }
}

pub fn decode_component_id(id: core_wire::ComponentId) -> ComponentId {
    ComponentId(id.uuid.into())
}

pub fn encode_account_id(id: AccountId) -> core_wire::AccountId {
    core_wire::AccountId { uuid: id.0.into() }
}

pub fn decode_account_id(id: core_wire::AccountId) -> AccountId {
    AccountId(id.uuid.into())
}

pub fn encode_agent_id(id: AgentId) -> core_wire::AgentId {
    core_wire::AgentId { uuid: id.0.into() }
}

pub fn decode_agent_id(id: core_wire::AgentId) -> AgentId {
    AgentId(id.uuid.into())
}

pub fn encode_promise_id(id: PromiseId) -> core_wire::PromiseId {
    core_wire::PromiseId {
        agent_id: encode_agent_id(id.agent_id),
        fingerprint: id.fingerprint.0.into(),
        oplog_idx: id.oplog_idx.into(),
    }
}

pub fn decode_promise_id(id: core_wire::PromiseId) -> PromiseId {
    PromiseId {
        agent_id: decode_agent_id(id.agent_id),
        fingerprint: AgentFingerprint(id.fingerprint.into()),
        oplog_idx: OplogIndex::from_u64(id.oplog_idx),
    }
}

/// Errors that can occur while converting between the agent schema layer and
/// the `golem:agent/common@2.0.0` wire bindings.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentWitError {
    /// Failed while flattening a recursive schema into the wire graph.
    Encode(EncodeError),
    /// Failed while reconstructing a recursive schema from the wire graph.
    Decode(DecodeError),
}

impl std::fmt::Display for AgentWitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentWitError::Encode(e) => write!(f, "agent schema encode error: {e}"),
            AgentWitError::Decode(e) => write!(f, "agent schema decode error: {e}"),
        }
    }
}

impl std::error::Error for AgentWitError {}

impl From<EncodeError> for AgentWitError {
    fn from(e: EncodeError) -> Self {
        AgentWitError::Encode(e)
    }
}

impl From<DecodeError> for AgentWitError {
    fn from(e: DecodeError) -> Self {
        AgentWitError::Decode(e)
    }
}

// ============================================================
// Schema-aware conversions (multi-root graph)
// ============================================================

/// Encode an [`AgentTypeSchema`] into the flat `golem:agent/common@2.0.0`
/// wire form. The agent's `defs` plus every constructor / method / config root
/// are folded into one shared [`wire::SchemaGraph`](golem_schema::schema::wit::wire::SchemaGraph).
pub fn encode_agent_type(ty: &AgentTypeSchema) -> Result<wire::AgentType, AgentWitError> {
    let mut enc = GraphEncoder::new(&ty.schema.defs)?;
    let constructor = encode_constructor(&mut enc, &ty.constructor)?;
    let methods = ty
        .methods
        .iter()
        .map(|m| encode_method(&mut enc, m))
        .collect::<Result<Vec<_>, _>>()?;
    let config = ty
        .config
        .iter()
        .map(|c| encode_config_declaration(&mut enc, c))
        .collect::<Result<Vec<_>, _>>()?;
    let dependencies = ty
        .dependencies
        .iter()
        .map(encode_dependency)
        .collect::<Result<Vec<_>, _>>()?;
    let schema = enc.finish();
    Ok(wire::AgentType {
        type_name: ty.type_name.0.clone(),
        kind: match ty.kind {
            AgentTypeKind::Regular => wire::AgentTypeKind::Regular,
            AgentTypeKind::HttpRouter => wire::AgentTypeKind::HttpRouter,
        },
        description: ty.description.clone(),
        source_language: ty.source_language.clone(),
        schema,
        constructor,
        methods,
        dependencies,
        mode: ty.mode.into(),
        serial: ty.serial,
        http_mount: ty.http_mount.clone().map(Into::into),
        snapshotting: ty.snapshotting.clone().into(),
        config,
        a2a: ty.a2a.clone().map(Into::into),
    })
}

/// Decode an `golem:agent/common@2.0.0` wire [`wire::AgentType`] into the
/// recursive [`AgentTypeSchema`].
pub fn decode_agent_type(w: &wire::AgentType) -> Result<AgentTypeSchema, AgentWitError> {
    let dec = GraphDecoder::new(&w.schema)?;
    let mut schema = SchemaGraph::empty();
    schema.defs = dec.decode_defs()?;
    let constructor = decode_constructor(&dec, &w.constructor)?;
    let methods = w
        .methods
        .iter()
        .map(|m| decode_method(&dec, m))
        .collect::<Result<Vec<_>, _>>()?;
    let config = w
        .config
        .iter()
        .map(|c| decode_config_declaration(&dec, &schema, c))
        .collect::<Result<Vec<_>, _>>()?;
    let dependencies = w
        .dependencies
        .iter()
        .map(decode_dependency)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AgentTypeSchema {
        type_name: AgentTypeName(w.type_name.clone()),
        kind: match w.kind {
            wire::AgentTypeKind::Regular => AgentTypeKind::Regular,
            wire::AgentTypeKind::HttpRouter => AgentTypeKind::HttpRouter,
        },
        description: w.description.clone(),
        source_language: w.source_language.clone(),
        schema,
        constructor,
        methods,
        dependencies,
        mode: w.mode.into(),
        serial: w.serial,
        http_mount: w.http_mount.clone().map(Into::into),
        snapshotting: w.snapshotting.into(),
        config,
        a2a: w.a2a.clone().map(Into::into),
    })
}

/// Encode a [`RegisteredAgentTypeSchema`] into the wire form. The implementer is
/// host-side metadata that does not cross this interface.
pub fn encode_registered_agent_type(
    rt: &RegisteredAgentTypeSchema,
) -> Result<wire::RegisteredAgentType, AgentWitError> {
    Ok(wire::RegisteredAgentType {
        agent_type: encode_agent_type(&rt.agent_type)?,
    })
}

fn encode_dependency(d: &AgentDependencySchema) -> Result<wire::AgentDependency, AgentWitError> {
    let mut enc = GraphEncoder::new(&d.schema.defs)?;
    let constructor = encode_constructor(&mut enc, &d.constructor)?;
    let methods = d
        .methods
        .iter()
        .map(|m| encode_method(&mut enc, m))
        .collect::<Result<Vec<_>, _>>()?;
    let schema = enc.finish();
    Ok(wire::AgentDependency {
        type_name: d.type_name.clone(),
        description: d.description.clone(),
        schema,
        constructor,
        methods,
    })
}

fn decode_dependency(d: &wire::AgentDependency) -> Result<AgentDependencySchema, AgentWitError> {
    let dec = GraphDecoder::new(&d.schema)?;
    let mut schema = SchemaGraph::empty();
    schema.defs = dec.decode_defs()?;
    let constructor = decode_constructor(&dec, &d.constructor)?;
    let methods = d
        .methods
        .iter()
        .map(|m| decode_method(&dec, m))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AgentDependencySchema {
        type_name: d.type_name.clone(),
        description: d.description.clone(),
        schema,
        constructor,
        methods,
    })
}

fn encode_constructor(
    enc: &mut GraphEncoder,
    c: &AgentConstructorSchema,
) -> Result<wire::AgentConstructor, AgentWitError> {
    Ok(wire::AgentConstructor {
        name: c.name.clone(),
        description: c.description.clone(),
        prompt_hint: c.prompt_hint.clone(),
        input_schema: encode_input_schema(enc, &c.input_schema)?,
    })
}

fn decode_constructor(
    dec: &GraphDecoder,
    c: &wire::AgentConstructor,
) -> Result<AgentConstructorSchema, AgentWitError> {
    Ok(AgentConstructorSchema {
        name: c.name.clone(),
        description: c.description.clone(),
        prompt_hint: c.prompt_hint.clone(),
        input_schema: decode_input_schema(dec, &c.input_schema)?,
    })
}

fn encode_method(
    enc: &mut GraphEncoder,
    m: &AgentMethodSchema,
) -> Result<wire::AgentMethod, AgentWitError> {
    Ok(wire::AgentMethod {
        name: m.name.clone(),
        description: m.description.clone(),
        http_endpoint: m.http_endpoint.iter().cloned().map(Into::into).collect(),
        prompt_hint: m.prompt_hint.clone(),
        input_schema: encode_input_schema(enc, &m.input_schema)?,
        output_schema: encode_output_schema(enc, &m.output_schema)?,
        read_only: m.read_only.clone().map(Into::into),
    })
}

fn decode_method(
    dec: &GraphDecoder,
    m: &wire::AgentMethod,
) -> Result<AgentMethodSchema, AgentWitError> {
    Ok(AgentMethodSchema {
        name: m.name.clone(),
        description: m.description.clone(),
        prompt_hint: m.prompt_hint.clone(),
        input_schema: decode_input_schema(dec, &m.input_schema)?,
        output_schema: decode_output_schema(dec, &m.output_schema)?,
        http_endpoint: m.http_endpoint.iter().cloned().map(Into::into).collect(),
        read_only: m.read_only.map(Into::into),
    })
}

fn encode_input_schema(
    enc: &mut GraphEncoder,
    s: &InputSchema,
) -> Result<wire::InputSchema, AgentWitError> {
    match s {
        InputSchema::Parameters(fields) => {
            let encoded = fields
                .iter()
                .map(|f| encode_named_field(enc, f))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(wire::InputSchema::Parameters(encoded))
        }
    }
}

fn decode_input_schema(
    dec: &GraphDecoder,
    s: &wire::InputSchema,
) -> Result<InputSchema, AgentWitError> {
    match s {
        wire::InputSchema::Parameters(fields) => {
            let decoded = fields
                .iter()
                .map(|f| decode_named_field(dec, f))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(InputSchema::Parameters(decoded))
        }
    }
}

fn encode_named_field(
    enc: &mut GraphEncoder,
    f: &NamedField,
) -> Result<wire::NamedField, AgentWitError> {
    let schema = enc.encode_type(&f.schema)?;
    Ok(wire::NamedField {
        name: f.name.clone(),
        source: encode_field_source(&f.source),
        schema,
        metadata: encode_metadata(&f.metadata),
    })
}

fn decode_named_field(
    dec: &GraphDecoder,
    f: &wire::NamedField,
) -> Result<NamedField, AgentWitError> {
    Ok(NamedField {
        name: f.name.clone(),
        source: decode_field_source(&f.source),
        schema: dec.decode_type_at(f.schema)?,
        metadata: decode_metadata(&f.metadata),
    })
}

fn encode_output_schema(
    enc: &mut GraphEncoder,
    o: &OutputSchema,
) -> Result<wire::OutputSchema, AgentWitError> {
    match o {
        OutputSchema::Unit => Ok(wire::OutputSchema::Unit),
        OutputSchema::Single(ty) => Ok(wire::OutputSchema::Single(enc.encode_type(ty)?)),
    }
}

fn decode_output_schema(
    dec: &GraphDecoder,
    o: &wire::OutputSchema,
) -> Result<OutputSchema, AgentWitError> {
    match o {
        wire::OutputSchema::Unit => Ok(OutputSchema::Unit),
        wire::OutputSchema::Single(idx) => {
            Ok(OutputSchema::Single(Box::new(dec.decode_type_at(*idx)?)))
        }
    }
}

fn encode_field_source(s: &FieldSource) -> wire::FieldSource {
    match s {
        FieldSource::UserSupplied => wire::FieldSource::UserSupplied,
    }
}

fn decode_field_source(s: &wire::FieldSource) -> FieldSource {
    match s {
        wire::FieldSource::UserSupplied => FieldSource::UserSupplied,
    }
}

fn encode_config_declaration(
    enc: &mut GraphEncoder,
    c: &AgentConfigDeclarationSchema,
) -> Result<wire::AgentConfigDeclaration, AgentWitError> {
    let value_type = enc.encode_type(&c.value_type)?;
    Ok(wire::AgentConfigDeclaration {
        source: c.source.into(),
        path: c.path.clone(),
        value_type,
        default_value: c.default_value.as_ref().map(encode_value).transpose()?,
    })
}

fn decode_config_declaration(
    dec: &GraphDecoder,
    _graph: &SchemaGraph,
    c: &wire::AgentConfigDeclaration,
) -> Result<AgentConfigDeclarationSchema, AgentWitError> {
    let value_type = dec.decode_type_at(c.value_type)?;
    Ok(AgentConfigDeclarationSchema {
        source: c.source.into(),
        path: c.path.clone(),
        value_type,
        default_value: c.default_value.as_ref().map(decode_value).transpose()?,
    })
}

// ============================================================
// Agent error
// ============================================================

/// Encode the canonical [`AgentError`](golem_common::model::agent::AgentError) into
/// its wire form. The `CustomError` payload is a self-contained typed value.
pub fn encode_agent_error(
    e: &golem_common::model::agent::AgentError,
) -> Result<core_wire::AgentError, AgentWitError> {
    use golem_common::model::agent::AgentError as M;
    Ok(match e {
        M::InvalidInput(s) => core_wire::AgentError::InvalidInput(s.clone()),
        M::InvalidMethod(s) => core_wire::AgentError::InvalidMethod(s.clone()),
        M::InvalidType(s) => core_wire::AgentError::InvalidType(s.clone()),
        M::InvalidAgentId(s) => core_wire::AgentError::InvalidAgentId(s.clone()),
        M::CustomError(typed) => core_wire::AgentError::CustomError(encode_typed(typed)?),
        M::Cancelled => core_wire::AgentError::Cancelled,
    })
}

/// Decode a wire [`core_wire::AgentError`] into the canonical
/// [`AgentError`](golem_common::model::agent::AgentError).
pub fn decode_agent_error(
    w: core_wire::AgentError,
) -> Result<golem_common::model::agent::AgentError, AgentWitError> {
    use golem_common::model::agent::AgentError as M;
    Ok(match w {
        core_wire::AgentError::InvalidInput(s) => M::InvalidInput(s),
        core_wire::AgentError::InvalidMethod(s) => M::InvalidMethod(s),
        core_wire::AgentError::InvalidType(s) => M::InvalidType(s),
        core_wire::AgentError::InvalidAgentId(s) => M::InvalidAgentId(s),
        core_wire::AgentError::CustomError(typed) => M::CustomError(decode_typed(&typed)?),
        core_wire::AgentError::Cancelled => M::Cancelled,
    })
}

/// Host-only decode of a guest-returned [`core_wire::AgentError`] at a boundary that
/// does not permit quota tokens.
///
/// A guest returns an `agent-error` (the `Err` arm of `initialize` / `invoke` /
/// `discover-agent-types`) after its export has already returned, so the
/// instance — and its resource table — stay alive while the host decodes the
/// result. The `custom-error` payload is a guest-owned `typed-schema-value`
/// whose owned `quota-token` handles were transferred into the resource table;
/// since domain errors must never carry a capability, this decodes the payload
/// through the rejecting path, which deletes any such handle from the table
/// (rather than leaking it) and rejects the value with
/// [`DecodeError::QuotaTokenNotPermitted`].
pub fn decode_agent_error_rejecting_quota_with<
    D: golem_schema::schema::wit::QuotaTokenHandleDropper
        + golem_schema::schema::wit::SecretHandleDropper
        + golem_schema::schema::wit::PermissionCardHandleDropper,
>(
    w: core_wire::AgentError,
    dropper: &mut D,
) -> Result<golem_common::model::agent::AgentError, AgentWitError> {
    use golem_common::model::agent::AgentError as M;
    use golem_schema::schema::wit::decode_typed_rejecting_quota_with;
    Ok(match w {
        core_wire::AgentError::InvalidInput(s) => M::InvalidInput(s),
        core_wire::AgentError::InvalidMethod(s) => M::InvalidMethod(s),
        core_wire::AgentError::InvalidType(s) => M::InvalidType(s),
        core_wire::AgentError::InvalidAgentId(s) => M::InvalidAgentId(s),
        core_wire::AgentError::Cancelled => M::Cancelled,
        core_wire::AgentError::CustomError(typed) => {
            M::CustomError(decode_typed_rejecting_quota_with(typed, dropper)?)
        }
    })
}

// ============================================================
// Non-schema structural conversions (base_model <-> wire)
//
// These mirror `golem_common::model::agent::conversions`; the underlying WIT records
// are byte-identical to the legacy `golem:agent@1.5.0` form.
// ============================================================

impl From<wire::AgentMode> for AgentMode {
    fn from(value: wire::AgentMode) -> Self {
        match value {
            wire::AgentMode::Durable => Self::Durable,
            wire::AgentMode::Ephemeral => Self::Ephemeral,
        }
    }
}

impl From<AgentMode> for wire::AgentMode {
    fn from(value: AgentMode) -> Self {
        match value {
            AgentMode::Durable => wire::AgentMode::Durable,
            AgentMode::Ephemeral => wire::AgentMode::Ephemeral,
        }
    }
}

impl From<wire::ReadOnlyConfig> for ReadOnlyConfig {
    fn from(value: wire::ReadOnlyConfig) -> Self {
        Self {
            cache_policy: value.cache_policy.into(),
        }
    }
}

impl From<ReadOnlyConfig> for wire::ReadOnlyConfig {
    fn from(value: ReadOnlyConfig) -> Self {
        Self {
            cache_policy: value.cache_policy.into(),
        }
    }
}

impl From<wire::CachePolicy> for CachePolicy {
    fn from(value: wire::CachePolicy) -> Self {
        match value {
            wire::CachePolicy::NoCache => Self::NoCache(Empty {}),
            wire::CachePolicy::UntilWrite => Self::UntilWrite(Empty {}),
            wire::CachePolicy::Ttl(nanos) => Self::Ttl(CachePolicyTtl {
                duration_nanos: nanos,
            }),
        }
    }
}

impl From<CachePolicy> for wire::CachePolicy {
    fn from(value: CachePolicy) -> Self {
        match value {
            CachePolicy::NoCache(_) => Self::NoCache,
            CachePolicy::UntilWrite(_) => Self::UntilWrite,
            CachePolicy::Ttl(ttl) => Self::Ttl(ttl.duration_nanos),
        }
    }
}

impl From<A2aDetails> for wire::A2aDetails {
    fn from(value: A2aDetails) -> Self {
        Self {
            handler: value.handler,
            accepts: value.accepts,
            produces: value.produces,
            skills: value
                .skills
                .into_iter()
                .map(|skill| wire::A2aSkill {
                    id: skill.id,
                    name: skill.name,
                    description: skill.description,
                    tags: skill.tags,
                    examples: skill.examples,
                })
                .collect(),
        }
    }
}

impl From<wire::A2aDetails> for A2aDetails {
    fn from(value: wire::A2aDetails) -> Self {
        Self {
            handler: value.handler,
            accepts: value.accepts,
            produces: value.produces,
            skills: value
                .skills
                .into_iter()
                .map(|skill| A2aSkill {
                    id: skill.id,
                    name: skill.name,
                    description: skill.description,
                    tags: skill.tags,
                    examples: skill.examples,
                })
                .collect(),
        }
    }
}

impl From<HttpMountDetails> for wire::HttpMountDetails {
    fn from(value: HttpMountDetails) -> Self {
        Self {
            path_prefix: value.path_prefix.into_iter().map(Into::into).collect(),
            auth_details: value.auth_details.map(Into::into),
            phantom_agent: value.phantom_agent,
            agent_id_binding: value.agent_id_binding.map(Into::into),
            create_route: value
                .create_route
                .map(|path| path.into_iter().map(Into::into).collect()),
            cors_options: value.cors_options.into(),
            webhook_suffix: value.webhook_suffix.into_iter().map(Into::into).collect(),
            static_bindings: value.static_bindings.into_iter().map(Into::into).collect(),
            filesystem_bindings: value
                .filesystem_bindings
                .into_iter()
                .map(Into::into)
                .collect(),
            file_response_headers: value
                .file_response_headers
                .into_iter()
                .map(Into::into)
                .collect(),
            openapi_provider_method: value.openapi_provider_method,
        }
    }
}

impl From<wire::HttpMountDetails> for HttpMountDetails {
    fn from(value: wire::HttpMountDetails) -> Self {
        Self {
            path_prefix: value.path_prefix.into_iter().map(Into::into).collect(),
            auth_details: value.auth_details.map(Into::into),
            phantom_agent: value.phantom_agent,
            agent_id_binding: value.agent_id_binding.map(Into::into),
            create_route: value
                .create_route
                .map(|path| path.into_iter().map(Into::into).collect()),
            cors_options: value.cors_options.into(),
            webhook_suffix: value.webhook_suffix.into_iter().map(Into::into).collect(),
            static_bindings: value.static_bindings.into_iter().map(Into::into).collect(),
            filesystem_bindings: value
                .filesystem_bindings
                .into_iter()
                .map(Into::into)
                .collect(),
            file_response_headers: value
                .file_response_headers
                .into_iter()
                .map(Into::into)
                .collect(),
            openapi_provider_method: value.openapi_provider_method,
        }
    }
}

impl From<AgentIdBinding> for wire::AgentIdBinding {
    fn from(value: AgentIdBinding) -> Self {
        match value {
            AgentIdBinding::Path(value) => {
                Self::Path(wire::AgentIdBindingDetails { name: value.name })
            }
            AgentIdBinding::Query(value) => {
                Self::Query(wire::AgentIdBindingDetails { name: value.name })
            }
        }
    }
}

impl From<wire::AgentIdBinding> for AgentIdBinding {
    fn from(value: wire::AgentIdBinding) -> Self {
        match value {
            wire::AgentIdBinding::Path(value) => {
                Self::Path(AgentIdBindingDetails { name: value.name })
            }
            wire::AgentIdBinding::Query(value) => {
                Self::Query(AgentIdBindingDetails { name: value.name })
            }
        }
    }
}

impl From<HttpEndpointDetails> for wire::HttpEndpointDetails {
    fn from(value: HttpEndpointDetails) -> Self {
        Self {
            http_method: value.http_method.into(),
            path_suffix: value.path_suffix.into_iter().map(Into::into).collect(),
            header_vars: value.header_vars.into_iter().map(Into::into).collect(),
            query_vars: value.query_vars.into_iter().map(Into::into).collect(),
            auth_details: value.auth_details.map(Into::into),
            cors_options: value.cors_options.into(),
            mode: value.mode.map(Into::into),
            durable_streams: value.durable_streams.map(Into::into),
        }
    }
}

impl From<wire::HttpEndpointDetails> for HttpEndpointDetails {
    fn from(value: wire::HttpEndpointDetails) -> Self {
        Self {
            http_method: value.http_method.into(),
            path_suffix: value.path_suffix.into_iter().map(Into::into).collect(),
            header_vars: value.header_vars.into_iter().map(Into::into).collect(),
            query_vars: value.query_vars.into_iter().map(Into::into).collect(),
            auth_details: value.auth_details.map(Into::into),
            cors_options: value.cors_options.into(),
            mode: value.mode.map(Into::into),
            durable_streams: value.durable_streams.map(Into::into),
        }
    }
}

impl From<HttpMethod> for wire::HttpMethod {
    fn from(value: HttpMethod) -> Self {
        match value {
            HttpMethod::Method(value) => Self::Method(value.into()),
            HttpMethod::Any(_) => Self::Any,
        }
    }
}

impl From<wire::HttpMethod> for HttpMethod {
    fn from(value: wire::HttpMethod) -> Self {
        match value {
            wire::HttpMethod::Method(value) => Self::Method(value.into()),
            wire::HttpMethod::Any => Self::Any(Empty {}),
        }
    }
}

impl From<CorsOptions> for wire::CorsOptions {
    fn from(value: CorsOptions) -> Self {
        Self {
            allowed_patterns: value.allowed_patterns,
        }
    }
}

impl From<wire::CorsOptions> for CorsOptions {
    fn from(value: wire::CorsOptions) -> Self {
        Self {
            allowed_patterns: value.allowed_patterns,
        }
    }
}

impl From<PathSegment> for wire::PathSegment {
    fn from(value: PathSegment) -> Self {
        match value {
            PathSegment::Segment(v) => Self::Segment(v.into()),
            PathSegment::SystemVariable(v) => Self::SystemVariable(v.value.into()),
        }
    }
}

impl From<wire::PathSegment> for PathSegment {
    fn from(value: wire::PathSegment) -> Self {
        match value {
            wire::PathSegment::Segment(value) => Self::Segment(value.into()),
            wire::PathSegment::SystemVariable(value) => {
                Self::SystemVariable(SystemVariableSegment {
                    value: value.into(),
                })
            }
        }
    }
}

impl From<SystemVariable> for wire::SystemVariable {
    fn from(value: SystemVariable) -> Self {
        match value {
            SystemVariable::AgentType => Self::AgentType,
            SystemVariable::AgentVersion => Self::AgentVersion,
        }
    }
}

impl From<wire::SystemVariable> for SystemVariable {
    fn from(value: wire::SystemVariable) -> Self {
        match value {
            wire::SystemVariable::AgentType => Self::AgentType,
            wire::SystemVariable::AgentVersion => Self::AgentVersion,
        }
    }
}

impl From<AgentHttpAuthDetails> for wire::AuthDetails {
    fn from(value: AgentHttpAuthDetails) -> Self {
        Self {
            required: value.required,
        }
    }
}

impl From<wire::AuthDetails> for AgentHttpAuthDetails {
    fn from(value: wire::AuthDetails) -> Self {
        Self {
            required: value.required,
        }
    }
}

fn environment_id_to_core2(value: EnvironmentId) -> golem_schema::schema::wit::wire::EnvironmentId {
    golem_schema::schema::wit::wire::EnvironmentId {
        uuid: value.0.into(),
    }
}

fn environment_id_from_core2(
    value: golem_schema::schema::wit::wire::EnvironmentId,
) -> EnvironmentId {
    EnvironmentId(value.uuid.into())
}

fn timestamp_to_core2(value: Timestamp) -> golem_schema::schema::wit::wire::Datetime {
    let value = prost_types::Timestamp::from(value);
    golem_schema::schema::wit::wire::Datetime {
        seconds: value.seconds,
        nanoseconds: value.nanos as u32,
    }
}

fn timestamp_from_core2(
    value: golem_schema::schema::wit::wire::Datetime,
) -> Result<Timestamp, String> {
    let seconds = u64::try_from(value.seconds)
        .map_err(|_| "Invalid field: authenticated-at: negative seconds".to_string())?;
    if value.nanoseconds >= 1_000_000_000 {
        return Err("Invalid field: authenticated-at: nanoseconds out of range".to_string());
    }
    Ok(Timestamp::from(prost_types::Timestamp {
        seconds: seconds as i64,
        nanos: value.nanoseconds as i32,
    }))
}

impl From<Pair> for wire::PrincipalRef {
    fn from(value: Pair) -> Self {
        Self {
            issuer: value.issuer,
            subject: value.subject,
        }
    }
}

impl From<wire::PrincipalRef> for Pair {
    fn from(value: wire::PrincipalRef) -> Self {
        Pair::new(value.issuer, value.subject)
    }
}

impl From<AccountAuthentication> for wire::AccountAuthentication {
    fn from(value: AccountAuthentication) -> Self {
        match value {
            AccountAuthentication::ApiToken => Self::ApiToken,
            AccountAuthentication::BootstrapToken => Self::BootstrapToken,
            AccountAuthentication::SignIn => Self::SignIn,
        }
    }
}

impl From<wire::AccountAuthentication> for AccountAuthentication {
    fn from(value: wire::AccountAuthentication) -> Self {
        match value {
            wire::AccountAuthentication::ApiToken => Self::ApiToken,
            wire::AccountAuthentication::BootstrapToken => Self::BootstrapToken,
            wire::AccountAuthentication::SignIn => Self::SignIn,
        }
    }
}

impl From<Principal> for wire::Principal {
    fn from(value: Principal) -> Self {
        let pair = value.pair().map(wire::PrincipalRef::from);
        match (value, pair) {
            (Principal::User(user), Some(pair)) => Self::User(wire::UserPrincipal {
                pair,
                claims: user.claims.as_json().to_string(),
                authenticated_at: timestamp_to_core2(user.authenticated_at),
            }),
            (Principal::Account(account), Some(pair)) => Self::Account(wire::AccountPrincipal {
                pair,
                account_id: encode_account_id(account.account_id),
                authentication: account.authentication.into(),
            }),
            (Principal::Agent(agent), Some(pair)) => Self::Agent(wire::AgentPrincipal {
                pair,
                agent_id: encode_agent_id(agent.address),
                agent_type: agent.agent_type.0,
                environment_id: environment_id_to_core2(agent.environment_id),
            }),
            (Principal::Tool(tool), Some(pair)) => Self::Tool(wire::ToolPrincipal {
                pair,
                environment_id: environment_id_to_core2(tool.environment_id),
                tool_name: tool.tool_name.to_string(),
            }),
            _ => Self::Anonymous,
        }
    }
}

impl TryFrom<wire::Principal> for Principal {
    type Error = String;

    /// Decodes a principal and checks that the pair it carries is the pair of its details, so a
    /// guest cannot present a pair that names another principal.
    fn try_from(value: wire::Principal) -> Result<Self, Self::Error> {
        fn check(principal: Principal, pair: Pair) -> Result<Principal, String> {
            if principal.pair().as_ref() == Some(&pair) {
                Ok(principal)
            } else {
                Err(format!(
                    "The pair {pair} does not belong to the principal's details"
                ))
            }
        }

        match value {
            wire::Principal::User(user) => Ok(Principal::User(UserPrincipal {
                pair: user.pair.into(),
                claims: Claims::from_json(user.claims)
                    .map_err(|error| format!("Invalid field: claims: {error}"))?,
                authenticated_at: timestamp_from_core2(user.authenticated_at)?,
            })),
            wire::Principal::Account(account) => {
                let pair = Pair::from(account.pair);
                check(
                    Principal::Account(AccountPrincipal {
                        issuer: pair.issuer.clone(),
                        account_id: decode_account_id(account.account_id),
                        authentication: account.authentication.into(),
                    }),
                    pair,
                )
            }
            wire::Principal::Agent(agent) => {
                let pair = Pair::from(agent.pair);
                let subject = GolemSubject::from_str(&pair.subject)
                    .map_err(|error| format!("Invalid agent subject: {error}"))?;
                let GolemSubject::Agent {
                    agent_id,
                    fingerprint,
                } = subject
                else {
                    return Err(
                        "The subject of an agent principal must be an agent subject".to_string()
                    );
                };
                let address = decode_agent_id(agent.agent_id);
                if agent_id != agent_subject_uuid(&address) {
                    return Err("The agent subject does not belong to the agent ID".to_string());
                }
                check(
                    Principal::Agent(AgentPrincipal {
                        issuer: pair.issuer.clone(),
                        agent_id,
                        address,
                        fingerprint,
                        agent_type: AgentTypeName(agent.agent_type),
                        environment_id: environment_id_from_core2(agent.environment_id),
                    }),
                    pair,
                )
            }
            wire::Principal::Tool(tool) => {
                let pair = Pair::from(tool.pair);
                check(
                    Principal::Tool(ToolPrincipal {
                        issuer: pair.issuer.clone(),
                        environment_id: environment_id_from_core2(tool.environment_id),
                        tool_name: ToolName::try_from(tool.tool_name)?,
                    }),
                    pair,
                )
            }
            wire::Principal::Anonymous => Ok(Principal::Anonymous),
        }
    }
}

impl From<TokenProvenance> for wire::TokenProvenance {
    fn from(value: TokenProvenance) -> Self {
        Self {
            id: value.id.into(),
            maker: value.maker.map(|maker| maker.into_pair().into()),
        }
    }
}

impl From<wire::TokenProvenance> for TokenProvenance {
    fn from(value: wire::TokenProvenance) -> Self {
        Self {
            id: value.id.into(),
            maker: value.maker.map(|maker| PrincipalRef::new(maker.into())),
        }
    }
}

impl From<Caller> for wire::Caller {
    fn from(value: Caller) -> Self {
        Self {
            original: value.original.into(),
            immediate: value.immediate.into(),
            tokens: value.tokens.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<wire::Caller> for Caller {
    type Error = String;

    fn try_from(value: wire::Caller) -> Result<Self, Self::Error> {
        Ok(Self {
            original: value.original.try_into()?,
            immediate: value.immediate.try_into()?,
            tokens: value.tokens.into_iter().map(Into::into).collect(),
        })
    }
}

impl From<wire::Snapshotting> for Snapshotting {
    fn from(value: wire::Snapshotting) -> Self {
        match value {
            wire::Snapshotting::Disabled => Self::Disabled(Empty {}),
            wire::Snapshotting::Enabled(enabled) => Self::Enabled(EnabledSnapshotting {
                trigger: enabled.trigger.into(),
                kind: enabled.kind.map(Into::into),
            }),
        }
    }
}

impl From<Snapshotting> for wire::Snapshotting {
    fn from(value: Snapshotting) -> Self {
        match value {
            Snapshotting::Disabled(_) => Self::Disabled,
            Snapshotting::Enabled(enabled) => Self::Enabled(wire::EnabledSnapshotting {
                trigger: enabled.trigger.into(),
                kind: enabled.kind.map(Into::into),
            }),
        }
    }
}

impl From<wire::SnapshotKind> for SnapshotKind {
    fn from(value: wire::SnapshotKind) -> Self {
        match value {
            wire::SnapshotKind::Application => Self::Application,
            wire::SnapshotKind::RuntimeImage => Self::RuntimeImage,
        }
    }
}

impl From<SnapshotKind> for wire::SnapshotKind {
    fn from(value: SnapshotKind) -> Self {
        match value {
            SnapshotKind::Application => Self::Application,
            SnapshotKind::RuntimeImage => Self::RuntimeImage,
        }
    }
}

impl From<wire::SnapshottingConfig> for SnapshottingConfig {
    fn from(value: wire::SnapshottingConfig) -> Self {
        match value {
            wire::SnapshottingConfig::Default => Self::Default(Empty {}),
            wire::SnapshottingConfig::Periodic(nanos) => Self::Periodic(SnapshottingPeriodic {
                duration_nanos: nanos,
            }),
            wire::SnapshottingConfig::EveryNInvocation(n) => {
                Self::EveryNInvocation(SnapshottingEveryNInvocation { count: n })
            }
        }
    }
}

impl From<SnapshottingConfig> for wire::SnapshottingConfig {
    fn from(value: SnapshottingConfig) -> Self {
        match value {
            SnapshottingConfig::Default(_) => Self::Default,
            SnapshottingConfig::Periodic(periodic) => Self::Periodic(periodic.duration_nanos),
            SnapshottingConfig::EveryNInvocation(every_n) => Self::EveryNInvocation(every_n.count),
        }
    }
}

impl From<wire::AgentConfigSource> for AgentConfigSource {
    fn from(value: wire::AgentConfigSource) -> Self {
        match value {
            wire::AgentConfigSource::Local => Self::Local,
            wire::AgentConfigSource::Secret => Self::Secret,
        }
    }
}

impl From<AgentConfigSource> for wire::AgentConfigSource {
    fn from(value: AgentConfigSource) -> Self {
        match value {
            AgentConfigSource::Local => Self::Local,
            AgentConfigSource::Secret => Self::Secret,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::schema::graph::{SchemaGraph, SchemaTypeDef};
    use golem_common::schema::metadata::{MetadataEnvelope, TypeId};
    use golem_common::schema::schema_type::{NamedFieldType, SchemaType};
    use golem_schema::Empty;
    use golem_schema::http::{
        CustomHttpMethod, ExactFileMapping, FileMapping, FileResponseHeader, LiteralSegment,
        SubtreeFileMapping,
    };
    use golem_schema::http::{
        DurableStreamInputSlotSource, DurableStreamOutputSlotSource, DurableStreamRouteLoadOptions,
        DurableStreamRouteOptions, DurableStreamSlotOptions, DurableStreamSlotSource,
        HttpRouteMode,
    };
    use test_r::test;

    fn point_def() -> SchemaTypeDef {
        SchemaTypeDef {
            id: TypeId("myapp.point".to_string()),
            name: Some("Point".to_string()),
            body: SchemaType::record(vec![
                NamedFieldType {
                    name: "x".to_string(),
                    body: SchemaType::u32(),
                    metadata: MetadataEnvelope::default(),
                },
                NamedFieldType {
                    name: "y".to_string(),
                    body: SchemaType::u32(),
                    metadata: MetadataEnvelope::default(),
                },
            ]),
        }
    }

    fn point_ref() -> SchemaType {
        SchemaType::Ref {
            id: TypeId("myapp.point".to_string()),
            metadata: MetadataEnvelope::default(),
        }
    }

    fn sample_agent_type() -> AgentTypeSchema {
        let mut schema = SchemaGraph::empty();
        schema.defs = vec![point_def()];

        let constructor = AgentConstructorSchema {
            name: Some("create".to_string()),
            description: "constructor".to_string(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![
                NamedField::user_supplied("origin", point_ref()),
                NamedField::user_supplied("label", SchemaType::string()),
            ]),
        };

        let method_single = AgentMethodSchema {
            name: "move-to".to_string(),
            description: "move".to_string(),
            prompt_hint: Some("hint".to_string()),
            input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
                "target",
                point_ref(),
            )]),
            output_schema: OutputSchema::Single(Box::new(point_ref())),
            http_endpoint: vec![HttpEndpointDetails {
                http_method: HttpMethod::Method(golem_schema::http::HttpMethod::Post(
                    Default::default(),
                )),
                path_suffix: vec![],
                header_vars: vec![],
                query_vars: vec![],
                auth_details: None,
                cors_options: CorsOptions {
                    allowed_patterns: vec![],
                },
                mode: Some(HttpRouteMode::Sse),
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
                            content_type: Some("application/vnd.golem.events".to_string()),
                        },
                    ],
                    load: Some(DurableStreamRouteLoadOptions {
                        max_concurrent_readers_per_stream: Some(8),
                        max_append_requests_per_second_per_stream: None,
                    }),
                }),
            }],
            read_only: None,
        };

        let method_unit = AgentMethodSchema {
            name: "reset".to_string(),
            description: "reset".to_string(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        };

        let mut dep_schema = SchemaGraph::empty();
        dep_schema.defs = vec![SchemaTypeDef {
            id: TypeId("dep.item".to_string()),
            name: None,
            body: SchemaType::list(SchemaType::string()),
        }];
        let dependency = AgentDependencySchema {
            type_name: "helper".to_string(),
            description: Some("a dependency".to_string()),
            schema: dep_schema,
            constructor: AgentConstructorSchema {
                name: None,
                description: "dep ctor".to_string(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![NamedField::user_supplied(
                    "items",
                    SchemaType::Ref {
                        id: TypeId("dep.item".to_string()),
                        metadata: MetadataEnvelope::default(),
                    },
                )]),
            },
            methods: vec![],
        };

        let config = vec![AgentConfigDeclarationSchema {
            source: AgentConfigSource::Local,
            path: vec!["api".to_string(), "key".to_string()],
            value_type: SchemaType::string(),
            default_value: Some(golem_common::schema::SchemaValue::String(
                "default-key".into(),
            )),
        }];

        AgentTypeSchema {
            type_name: AgentTypeName("my-agent".to_string()),
            kind: AgentTypeKind::Regular,
            description: "an agent".to_string(),
            source_language: "rust".to_string(),
            schema,
            constructor,
            methods: vec![method_single, method_unit],
            dependencies: vec![dependency],
            mode: AgentMode::Durable,
            serial: true,
            http_mount: None,
            snapshotting: Snapshotting::Disabled(Empty {}),
            config,
            a2a: None,
        }
    }

    #[test]
    fn agent_type_round_trips_through_wire() {
        let original = sample_agent_type();
        let wire = encode_agent_type(&original).expect("encode");
        let decoded = decode_agent_type(&wire).expect("decode");
        assert_eq!(decoded, original);
    }

    #[test]
    fn a2a_metadata_round_trips_and_its_absence_stays_absent() {
        let mut with_a2a = sample_agent_type();
        with_a2a.a2a = Some(A2aDetails {
            handler: "on-message".to_string(),
            accepts: vec!["text/plain".to_string(), "image/*".to_string()],
            produces: vec!["application/json".to_string()],
            skills: vec![
                A2aSkill {
                    id: "order-help".to_string(),
                    name: "Order help".to_string(),
                    description: None,
                    tags: vec!["orders".to_string()],
                    examples: vec![],
                },
                A2aSkill {
                    id: "refunds".to_string(),
                    name: "Refunds".to_string(),
                    description: Some("Starts a refund".to_string()),
                    tags: vec![],
                    examples: vec!["Refund order 42".to_string()],
                },
            ],
        });
        let without_a2a = sample_agent_type();

        for original in [with_a2a, without_a2a] {
            let wire = encode_agent_type(&original).expect("encode");
            assert_eq!(wire.a2a.is_some(), original.a2a.is_some());
            assert_eq!(decode_agent_type(&wire).expect("decode"), original);

            let proto =
                golem_api_grpc::proto::golem::schema::AgentTypeSchema::from(original.clone());
            assert_eq!(proto.a2a.is_some(), original.a2a.is_some());
            assert_eq!(AgentTypeSchema::try_from(proto).unwrap(), original);

            let json = serde_json::to_value(&original).unwrap();
            assert_eq!(json.get("a2a").is_some(), original.a2a.is_some());
            assert_eq!(
                serde_json::from_value::<AgentTypeSchema>(json).unwrap(),
                original
            );

            let bytes = desert_rust::serialize_to_byte_vec(&original).unwrap();
            assert_eq!(
                desert_rust::deserialize::<AgentTypeSchema>(&bytes).unwrap(),
                original
            );
        }

        // Undeclared options default to empty, and a missing `a2a` stays `None`.
        let mut json = serde_json::to_value(sample_agent_type()).unwrap();
        json["a2a"] = serde_json::json!({ "handler": "on-message" });
        let decoded = serde_json::from_value::<AgentTypeSchema>(json).unwrap();
        assert_eq!(
            decoded.a2a,
            Some(A2aDetails {
                handler: "on-message".to_string(),
                accepts: vec![],
                produces: vec![],
                skills: vec![],
            })
        );
    }

    #[test]
    fn http_metadata_round_trips_without_reordering_or_decoding() {
        for kind in [AgentTypeKind::Regular, AgentTypeKind::HttpRouter] {
            let mut original = sample_agent_type();
            original.kind = kind;
            original.http_mount = Some(HttpMountDetails {
                path_prefix: vec![PathSegment::Segment(
                    golem_schema::http::PathSegment::Literal(LiteralSegment {
                        value: "site".into(),
                    }),
                )],
                auth_details: Some(AgentHttpAuthDetails { required: true }),
                phantom_agent: false,
                agent_id_binding: None,
                create_route: None,
                cors_options: CorsOptions {
                    allowed_patterns: vec!["https://example.com".into()],
                },
                webhook_suffix: vec![],
                static_bindings: vec![
                    FileMapping::Subtree(SubtreeFileMapping {
                        public_prefix: vec![],
                        filesystem_root: "/public".into(),
                    }),
                    FileMapping::Exact(ExactFileMapping {
                        public_path: vec!["%2f".into()],
                        file_path: "/literal%20name".into(),
                    }),
                ],
                filesystem_bindings: vec![FileMapping::Exact(ExactFileMapping {
                    public_path: vec!["report".into()],
                    file_path: "/data/report.txt".into(),
                })],
                file_response_headers: vec![
                    FileResponseHeader {
                        name: "Content-Security-Policy".into(),
                        value: "default-src 'none'".into(),
                    },
                    FileResponseHeader {
                        name: "Referrer-Policy".into(),
                        value: "no-referrer".into(),
                    },
                ],
                openapi_provider_method: Some("describe-site".into()),
            });
            // Transport round trips preserve metadata independently of role validation.
            let wire = encode_agent_type(&original).unwrap();
            assert_eq!(decode_agent_type(&wire).unwrap(), original);
            let proto: golem_api_grpc::proto::golem::schema::AgentTypeSchema =
                original.clone().into();
            assert_eq!(AgentTypeSchema::try_from(proto).unwrap(), original);
            let json = serde_json::to_value(&original).unwrap();
            assert_eq!(
                serde_json::from_value::<AgentTypeSchema>(json).unwrap(),
                original
            );
            let bytes = desert_rust::serialize_to_byte_vec(&original).unwrap();
            assert_eq!(
                desert_rust::deserialize::<AgentTypeSchema>(&bytes).unwrap(),
                original
            );
            assert_eq!(
                original.clone().normalized().http_mount,
                original.http_mount
            );
        }
    }

    #[test]
    fn agent_id_binding_round_trips_through_all_transports() {
        for create_route in [
            None,
            Some(vec![]),
            Some(vec![PathSegment::Segment(
                golem_schema::http::PathSegment::Literal(LiteralSegment {
                    value: "create".into(),
                }),
            )]),
        ] {
            for binding in [
                AgentIdBinding::Path(AgentIdBindingDetails {
                    name: "instance".into(),
                }),
                AgentIdBinding::Query(AgentIdBindingDetails {
                    name: "other-instance".into(),
                }),
            ] {
                let mut original = sample_agent_type();
                original.http_mount = Some(HttpMountDetails {
                    path_prefix: vec![],
                    auth_details: None,
                    phantom_agent: false,
                    agent_id_binding: Some(binding),
                    create_route: create_route.clone(),
                    cors_options: CorsOptions {
                        allowed_patterns: vec![],
                    },
                    webhook_suffix: vec![],
                    static_bindings: vec![],
                    filesystem_bindings: vec![],
                    file_response_headers: vec![FileResponseHeader {
                        name: "Referrer-Policy".into(),
                        value: "no-referrer".into(),
                    }],
                    openapi_provider_method: None,
                });
                let wire = encode_agent_type(&original).unwrap();
                assert_eq!(decode_agent_type(&wire).unwrap(), original);
                let proto: golem_api_grpc::proto::golem::schema::AgentTypeSchema =
                    original.clone().into();
                assert_eq!(AgentTypeSchema::try_from(proto).unwrap(), original);
                let json = serde_json::to_value(&original).unwrap();
                assert_eq!(
                    serde_json::from_value::<AgentTypeSchema>(json).unwrap(),
                    original
                );
                let bytes = desert_rust::serialize_to_byte_vec(&original).unwrap();
                assert_eq!(
                    desert_rust::deserialize::<AgentTypeSchema>(&bytes).unwrap(),
                    original
                );
            }
        }
        let malformed = golem_api_grpc::proto::golem::component::AgentIdBinding { source: None };
        assert!(AgentIdBinding::try_from(malformed).is_err());
    }

    #[test]
    fn agent_kind_is_required_and_closed() {
        let original = sample_agent_type();
        let mut json = serde_json::to_value(&original).unwrap();
        json.as_object_mut().unwrap().remove("kind");
        assert!(serde_json::from_value::<AgentTypeSchema>(json.clone()).is_err());
        json["kind"] = serde_json::json!("unknown");
        assert!(serde_json::from_value::<AgentTypeSchema>(json).is_err());
        for kind in [0, -1, 3, i32::MAX] {
            let mut proto: golem_api_grpc::proto::golem::schema::AgentTypeSchema =
                original.clone().into();
            proto.kind = kind;
            assert!(AgentTypeSchema::try_from(proto).is_err());
        }
        assert_eq!(
            serde_json::to_value(AgentTypeKind::HttpRouter).unwrap(),
            "http-router"
        );
        assert_eq!(
            serde_json::to_value(AgentTypeKind::Regular).unwrap(),
            "regular"
        );
    }

    #[test]
    fn any_matcher_is_not_a_concrete_extension_method() {
        let any = HttpMethod::Any(Empty {});
        let custom = HttpMethod::Method(golem_schema::http::HttpMethod::Custom(CustomHttpMethod {
            value: "ANY".into(),
        }));
        assert!(http::Method::try_from(any.clone()).is_err());
        assert_eq!(
            http::Method::try_from(custom.clone()).unwrap().as_str(),
            "ANY"
        );
        for method in [any, custom] {
            let wire: wire::HttpMethod = method.clone().into();
            assert_eq!(HttpMethod::from(wire), method);
            let proto: golem_api_grpc::proto::golem::component::HttpMethod = method.clone().into();
            assert_eq!(HttpMethod::try_from(proto).unwrap(), method);
            let json = serde_json::to_value(&method).unwrap();
            assert_eq!(serde_json::from_value::<HttpMethod>(json).unwrap(), method);
            let bytes = desert_rust::serialize_to_byte_vec(&method).unwrap();
            assert_eq!(
                desert_rust::deserialize::<HttpMethod>(&bytes).unwrap(),
                method
            );
        }
        assert!(
            FileMapping::try_from(golem_schema::proto::golem::http::FileMapping { value: None })
                .is_err()
        );
    }

    #[test]
    fn agent_error_round_trips_through_wire() {
        let cases = [
            golem_common::model::agent::AgentError::InvalidInput("bad".to_string()),
            golem_common::model::agent::AgentError::InvalidMethod("nope".to_string()),
            golem_common::model::agent::AgentError::InvalidType("type".to_string()),
            golem_common::model::agent::AgentError::InvalidAgentId("id".to_string()),
            golem_common::model::agent::AgentError::Cancelled,
        ];
        for original in cases {
            let wire = encode_agent_error(&original).expect("encode");
            let decoded = decode_agent_error(wire).expect("decode");
            assert_eq!(format!("{decoded}"), format!("{original}"));
        }
    }

    #[test]
    fn caller_wit_round_trips_every_kind() {
        use golem_common::base_model::caller::Caller;
        use golem_common::base_model::caller::test_support::{every_principal, sample_caller};

        let mut callers = vec![sample_caller()];
        for original in every_principal() {
            for immediate in every_principal() {
                callers.push(Caller {
                    original: original.clone(),
                    immediate,
                    tokens: sample_caller().tokens,
                });
            }
        }
        for caller in callers {
            let wire = wire::Caller::from(caller.clone());
            let back = Caller::try_from(wire).expect("decode");
            assert_eq!(back, caller);
        }
    }

    #[test]
    fn caller_wit_refuses_a_pair_that_does_not_belong_to_the_principal() {
        use golem_common::base_model::caller::Principal;
        use golem_common::base_model::caller::test_support::{
            account_principal, agent_principal, tool_principal,
        };

        let mut account = wire::Principal::from(account_principal());
        let wire::Principal::Account(details) = &mut account else {
            unreachable!()
        };
        details.account_id = encode_account_id(AccountId(uuid::Uuid::from_u128(0xbad)));
        assert!(Principal::try_from(account).is_err());

        let mut tool = wire::Principal::from(tool_principal());
        let wire::Principal::Tool(details) = &mut tool else {
            unreachable!()
        };
        details.tool_name = "other".to_string();
        assert!(Principal::try_from(tool).is_err());

        // The subject of an agent must belong to the agent ID that the principal carries.
        let mut agent = wire::Principal::from(agent_principal());
        let wire::Principal::Agent(details) = &mut agent else {
            unreachable!()
        };
        details.agent_id = encode_agent_id(AgentId::from_parts(7, 0xbad));
        assert!(Principal::try_from(agent).is_err());

        // A subject of another kind is refused.
        let mut agent = wire::Principal::from(agent_principal());
        let wire::Principal::Agent(details) = &mut agent else {
            unreachable!()
        };
        details.pair.subject = "account:00000000-0000-0000-0000-000000000bad".to_string();
        assert!(Principal::try_from(agent).is_err());
    }
}

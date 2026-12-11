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

//! Agent-facing schema format: input/output schemas, named fields with source
//! annotations, and the typed identifier for an instantiated agent.
//!
//! These types describe the shape of agent constructor and method signatures
//! in terms of the recursive [`SchemaType`] model. They are intentionally
//! ordered and named on the input side, so that each input position can carry
//! both its declared schema and a [`FieldSource`] annotation that tells the
//! runtime where the value comes from.
//!
//! Outputs are either [`OutputSchema::Unit`] (no return value) or a single
//! [`SchemaType`]. A "multimodal" output is just `Single(list<union<…>>)`
//! with `role = Multimodal` on the inner element type; no separate enum
//! case is needed.
//!
//! [`ParsedAgentKey`] is the typed identifier for an instantiated agent. The
//! constructor parameters travel as a self-contained [`TypedSchemaValue`]
//! pair so receivers do not need an external schema registry to interpret
//! the value tree.

use crate::base_model::agent::{
    A2aDetails, AgentConfigSource, AgentMode, AgentTypeName, HttpEndpointDetails, HttpMountDetails,
    ReadOnlyConfig, RegisteredAgentTypeImplementer, Snapshotting,
};
use crate::schema::graph::{SchemaGraph, TypedSchemaValue};
use crate::schema::metadata::{MetadataEnvelope, Role};
use crate::schema::schema_type::{NamedFieldType, SchemaType};
use crate::schema::schema_value::SchemaValue;
use crate::schema::validation::placement::validate_agent_type_placement;
use crate::schema::validation::value::{validate_record_fields, validate_value};
use crate::schema::validation::{SchemaError, validate_root_type};
use golem_schema_derive::{FromSchema, IntoSchema};
use serde::{Deserialize, Serialize};

/// Name of the synthetic single user-supplied field that carries the parts of
/// a multimodal agent input (`list<variant<… Role::Multimodal>>`).
pub const MULTIMODAL_PARTS_FIELD_NAME: &str = "parts";

/// Name of the synthetic field used to wrap a single-value (non-multimodal)
/// agent output that has no declared field name of its own.
pub const FALLBACK_OUTPUT_FIELD_NAME: &str = "value";

/// Lift a bare schema-native [`SchemaValue`] plus an agent constructor/method
/// [`InputSchema`] and its owning [`SchemaGraph`] into a validated
/// [`TypedSchemaValue`].
///
/// The caller provides every field of the input schema, so the incoming value
/// must contain exactly the declared fields.
///
/// The synthesized input record is the single root of the returned value, so
/// its `defs` are projected to exactly the named-type definitions reachable
/// from that root (see [`SchemaGraph`] and [`reachable_defs`]). This keeps the
/// result self-contained — every `SchemaType::Ref` in the field bodies resolves
/// during validation and for any later receiver — while dropping the rest of
/// the agent's multi-root definition registry, which the value can never
/// reference.
pub fn json_input_schema_value_to_typed_schema_value(
    value: SchemaValue,
    graph: &SchemaGraph,
    input_schema: &InputSchema,
) -> Result<TypedSchemaValue, String> {
    let result_graph = projected_input_graph(graph, input_schema);
    validate_input_value(&result_graph, &value)?;
    Ok(TypedSchemaValue::new(result_graph, value))
}

fn projected_input_graph(graph: &SchemaGraph, input_schema: &InputSchema) -> SchemaGraph {
    let fields = input_schema
        .fields()
        .iter()
        .map(|field| NamedFieldType {
            name: field.name.clone(),
            body: field.schema.clone(),
            metadata: field.metadata.clone(),
        })
        .collect();
    let root = SchemaType::record(fields);
    SchemaGraph {
        defs: reachable_defs(graph, &root),
        root,
    }
}

fn validate_input_value(graph: &SchemaGraph, value: &SchemaValue) -> Result<(), String> {
    let validation = match (&graph.root, value) {
        (
            SchemaType::Record {
                fields: field_types,
                ..
            },
            SchemaValue::Record { fields: values },
        ) => validate_record_fields(
            graph,
            field_types
                .iter()
                .map(|field| (field.name.as_str(), &field.body)),
            values,
        ),
        _ => validate_value(graph, &graph.root, value),
    };
    validation.map_err(|errors| {
        errors
            .into_iter()
            .map(|err| err.to_string())
            .collect::<Vec<_>>()
            .join("; ")
    })
}

/// Validate caller-supplied fields without constructing a projected schema graph.
/// Auto-injected fields are excluded; references resolve in the owning graph.
pub fn validate_input_schema_value(
    graph: &SchemaGraph,
    input_schema: &InputSchema,
    value: &SchemaValue,
) -> Result<(), String> {
    let validation = match value {
        SchemaValue::Record { fields } => validate_record_fields(
            graph,
            input_schema
                .fields()
                .iter()
                .filter(|field| matches!(field.source, FieldSource::UserSupplied))
                .map(|field| (field.name.as_str(), &field.schema)),
            fields,
        ),
        _ => validate_value(graph, &SchemaType::record(Vec::new()), value),
    };
    validation.map_err(|errors| {
        errors
            .into_iter()
            .map(|err| err.to_string())
            .collect::<Vec<_>>()
            .join("; ")
    })
}

pub use crate::schema::graph::reachable_defs;

/// Projects the value schema stored for an agent secret from the agent's config
/// declaration type: `secret<T>` or `option<secret<T>>` yields `T` with the definitions of
/// `agent_graph` reachable from it. Returns `None` for any other declaration type.
pub fn agent_secret_value_schema(
    agent_graph: &SchemaGraph,
    config_type: &SchemaType,
) -> Option<SchemaGraph> {
    let root = match resolve_schema_ref_lenient(agent_graph, config_type) {
        SchemaType::Secret { spec, .. } => (*spec.inner).clone(),
        SchemaType::Option { inner, .. } => match resolve_schema_ref_lenient(agent_graph, inner) {
            SchemaType::Secret { spec, .. } => (*spec.inner).clone(),
            _ => return None,
        },
        _ => return None,
    };

    Some(SchemaGraph {
        defs: reachable_defs(agent_graph, &root),
        root,
    })
}

/// Follows `Ref` indirections, stopping at the first cycle or dangling reference.
fn resolve_schema_ref_lenient<'a>(
    graph: &'a SchemaGraph,
    mut ty: &'a SchemaType,
) -> &'a SchemaType {
    let mut seen = std::collections::HashSet::new();
    while let SchemaType::Ref { id, .. } = ty {
        if !seen.insert(id.clone()) {
            break;
        }
        match graph.lookup(id) {
            Some(def) => ty = &def.body,
            None => break,
        }
    }
    ty
}

/// Build a self-contained [`TypedSchemaValue`] from an already-validated
/// [`SchemaValue`] and an explicit `root`, projecting `graph`'s definitions to
/// exactly those reachable from `root`.
///
/// Use this when `value` has already been decoded/validated against `graph` and
/// `root` and only a self-contained carrier needs to be produced: it projects
/// the reachable definition subset (see [`reachable_defs`]) instead of cloning
/// the agent's whole multi-root `defs` registry. This is the projection half of
/// [`json_input_schema_value_to_typed_schema_value`], without the validation
/// step.
pub fn typed_schema_value_with_projected_defs(
    graph: &SchemaGraph,
    root: SchemaType,
    value: SchemaValue,
) -> TypedSchemaValue {
    let defs = reachable_defs(graph, &root);
    TypedSchemaValue::new(SchemaGraph { defs, root }, value)
}

/// Input parameter list for an agent constructor or method.
///
/// The single [`InputSchema::Parameters`] case carries an ordered list of
/// [`NamedField`]s. Each field carries its name, its schema, its metadata,
/// and a [`FieldSource`] that tells the runtime where the value comes from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "tag", content = "value", rename_all = "kebab-case")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub enum InputSchema {
    Parameters(Vec<NamedField>),
}

impl InputSchema {
    /// Convenience: build a [`Parameters`](InputSchema::Parameters) input
    /// schema from an iterator of [`NamedField`]s.
    pub fn parameters(fields: impl IntoIterator<Item = NamedField>) -> Self {
        Self::Parameters(fields.into_iter().collect())
    }

    /// The parameter list, regardless of which `InputSchema` case this is.
    pub fn fields(&self) -> &[NamedField] {
        match self {
            Self::Parameters(fields) => fields,
        }
    }
}

/// Output schema of an agent method.
///
/// Multimodal outputs are expressed as
/// `Single(list<variant<…>> with role = Multimodal)`, not as a separate enum
/// case.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "tag", content = "value", rename_all = "kebab-case")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub enum OutputSchema {
    /// Method returns no value.
    Unit,
    /// Method returns exactly one value, shaped by the inner schema.
    Single(Box<SchemaType>),
}

impl OutputSchema {
    /// The schema of the returned value, if any.
    pub fn schema(&self) -> Option<&SchemaType> {
        match self {
            Self::Unit => None,
            Self::Single(ty) => Some(ty),
        }
    }
}

/// A single named field inside [`InputSchema::Parameters`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct NamedField {
    /// Field name in the input parameter list. Unique within the enclosing
    /// [`InputSchema::Parameters`].
    pub name: String,
    /// Where the value for this field comes from at invocation time.
    #[serde(default)]
    pub source: FieldSource,
    /// Schema of the field's value.
    pub schema: SchemaType,
    /// Per-field metadata (docs, aliases, examples, deprecation, role).
    #[serde(default, skip_serializing_if = "MetadataEnvelope::is_empty")]
    pub metadata: MetadataEnvelope,
}

impl NamedField {
    /// Convenience: construct a user-supplied field with no metadata.
    pub fn user_supplied(name: impl Into<String>, schema: SchemaType) -> Self {
        Self {
            name: name.into(),
            source: FieldSource::UserSupplied,
            schema,
            metadata: MetadataEnvelope::default(),
        }
    }
}

/// Where the value for a field comes from at invocation time.
#[derive(
    Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "tag", content = "value", rename_all = "kebab-case")]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub enum FieldSource {
    /// The caller provides the value when invoking the constructor or method.
    #[default]
    UserSupplied,
}

/// An agent type and its constructor parameters.
///
/// Carries the constructor parameters as a self-contained
/// [`TypedSchemaValue`] pair so receivers can interpret the parameter values
/// without an external schema registry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct ParsedAgentKey {
    /// Agent type identifier (e.g. `"weather-agent"`).
    pub agent_type: AgentTypeName,
    /// Constructor parameters, paired with their self-contained schema graph.
    pub parameters: TypedSchemaValue,
}

impl ParsedAgentKey {
    pub fn new(agent_type: AgentTypeName, parameters: TypedSchemaValue) -> Self {
        Self {
            agent_type,
            parameters,
        }
    }
}

/// Combine ordered, independently-typed argument values into a single record
/// [`TypedSchemaValue`] representing an agent method's (or constructor's)
/// parameter list.
///
/// Each argument carries its own [`SchemaGraph`]; their named definitions are
/// merged (deduplicated by `TypeId`) and each argument's root type becomes a
/// positional field (`p0`, `p1`, …) of the resulting record. The value is a
/// [`SchemaValue::Record`](crate::schema::schema_value::SchemaValue::Record)
/// of the argument values in declaration order.
///
/// This is the schema-native replacement for the test DSL's legacy
/// `data_value!` builder: callers pass values whose types implement
/// [`IntoSchema`](crate::schema::IntoSchema) and obtain a self-contained typed
/// carrier ready to hand to the invocation DSL.
pub fn build_input_record(
    args: Vec<TypedSchemaValue>,
) -> Result<TypedSchemaValue, crate::schema::MergeError> {
    use crate::schema::conversion::merge_agent_graphs;
    use crate::schema::schema_type::NamedFieldType;
    use crate::schema::schema_value::SchemaValue;

    let merged = merge_agent_graphs(args.iter().map(|arg| arg.graph().clone()))?;

    let mut fields = Vec::with_capacity(args.len());
    let mut values = Vec::with_capacity(args.len());
    for (idx, arg) in args.into_iter().enumerate() {
        let (graph, value) = arg.into_parts();
        fields.push(NamedFieldType {
            name: format!("p{idx}"),
            body: graph.root,
            metadata: MetadataEnvelope::default(),
        });
        values.push(value);
    }

    let graph = SchemaGraph {
        defs: merged.defs,
        root: SchemaType::record(fields),
    };
    Ok(TypedSchemaValue::new(
        graph,
        SchemaValue::Record { fields: values },
    ))
}

/// Constructor signature for an agent type, schema-layer form.
///
/// Mirrors the legacy `AgentConstructor`, with `input_schema` replaced by the
/// new [`InputSchema`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct AgentConstructorSchema {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_hint: Option<String>,
    pub input_schema: InputSchema,
}

/// Method signature on an agent type, schema-layer form.
///
/// Mirrors the legacy `AgentMethod`, with `input_schema` / `output_schema`
/// replaced by [`InputSchema`] / [`OutputSchema`]. Non-schema fields
/// (`http_endpoint`, `read_only`) are carried verbatim from the legacy
/// representation during the transition; they are not part of the schema
/// layer's core concern.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct AgentMethodSchema {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_hint: Option<String>,
    pub input_schema: InputSchema,
    pub output_schema: OutputSchema,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http_endpoint: Vec<HttpEndpointDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<ReadOnlyConfig>,
}

impl AgentMethodSchema {
    /// Validates the caller-supplied parameter record against this method's
    /// input schema and the owning agent's graph.
    pub fn validate_input(&self, graph: &SchemaGraph, input: &SchemaValue) -> Result<(), String> {
        validate_input_schema_value(graph, &self.input_schema, input)
    }

    /// Returns whether a caller-supplied input or the output of this method can
    /// contain a stream, following references through the owning agent's graph.
    pub fn uses_streams(&self, graph: &SchemaGraph) -> bool {
        self.input_schema
            .fields()
            .iter()
            .filter(|field| matches!(field.source, FieldSource::UserSupplied))
            .any(|field| contains_stream_in_graph(graph, &field.schema))
            || self
                .output_schema
                .schema()
                .is_some_and(|output| contains_stream_in_graph(graph, output))
    }
}

/// Dependent agent type, schema-layer form.
///
/// Owns its own [`SchemaGraph`] — a dependent agent is independently
/// published, so it brings a self-contained graph rather than sharing a
/// namespace with the parent agent. Constructor and method input/output
/// bodies may use [`SchemaType::Ref`] resolving against `schema.defs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct AgentDependencySchema {
    pub type_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Named-type registry shared by this dependency's constructor and
    /// methods. Refs in those bodies resolve against this graph, not the
    /// parent [`AgentTypeSchema::schema`]. Use [`SchemaGraph::empty`] when
    /// there are no shared definitions to declare.
    ///
    /// The graph's `root` field is a placeholder (empty record) — only
    /// `defs` is consumed by agent-layer helpers.
    #[serde(default = "SchemaGraph::empty")]
    pub schema: SchemaGraph,
    pub constructor: AgentConstructorSchema,
    pub methods: Vec<AgentMethodSchema>,
}

/// Full agent type declaration, schema-layer form.
///
/// Owns a per-agent [`SchemaGraph`] that is shared by this agent's
/// constructor and methods. Shared types across methods become
/// first-class named definitions referenced by [`SchemaType::Ref`]
/// rather than duplicated inline subtrees.
///
/// Dependencies (`AgentDependencySchema`) each carry their own
/// [`SchemaGraph`] — there is no cross-agent registry: two unrelated
/// agents that coincidentally define a same-named type do not share
/// definitions, and a dependency cannot reference defs from its parent
/// agent's graph.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct AgentTypeSchema {
    pub type_name: AgentTypeName,
    pub kind: AgentTypeKind,
    pub description: String,
    #[serde(default)]
    pub source_language: String,
    /// Named-type registry shared by this agent's constructor and methods.
    /// Each [`AgentDependencySchema`] in [`dependencies`](Self::dependencies)
    /// carries its own independent registry; this field does not cover them.
    /// Use [`SchemaGraph::empty`] when there are no shared definitions to
    /// declare.
    ///
    /// The graph's `root` field is a placeholder (empty record) — only
    /// `defs` is consumed by agent-layer helpers. The real roots are the
    /// constructor and method input/output bodies.
    #[serde(default = "SchemaGraph::empty")]
    pub schema: SchemaGraph,
    pub constructor: AgentConstructorSchema,
    pub methods: Vec<AgentMethodSchema>,
    pub dependencies: Vec<AgentDependencySchema>,
    pub mode: AgentMode,
    /// Whether the agent starts an invocation only while it is idle.
    pub serial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_mount: Option<HttpMountDetails>,
    pub snapshotting: Snapshotting,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<AgentConfigDeclarationSchema>,
    /// The A2A handler declaration, when the agent type has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a2a: Option<A2aDetails>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "kebab-case"))]
#[serde(rename_all = "kebab-case")]
pub enum AgentTypeKind {
    Regular,
    HttpRouter,
}

/// Schema-layer form of an agent config declaration.
///
/// Carries the `value_type` as a schema-native [`SchemaType`]. This keeps
/// [`AgentTypeSchema`] free of the legacy value/type carriers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct AgentConfigDeclarationSchema {
    pub source: AgentConfigSource,
    pub path: Vec<String>,
    pub value_type: SchemaType,
    /// Static data in `value_type`. `Some(SchemaValue::Option { inner: None })` is an
    /// explicit optional default; `None` means that no default was declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<SchemaValue>,
}

/// ID-free projection of an agent declaration and its implementer for discovery
/// and MCP export. Registry-assigned identities belong to the canonical
/// `RegisteredAgentType` and component metadata, not this projection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", derive(golem_schema_derive::PoemSchema))]
pub struct RegisteredAgentTypeSchema {
    pub agent_type: AgentTypeSchema,
    pub implemented_by: RegisteredAgentTypeImplementer,
}

impl AgentDependencySchema {
    pub fn normalized(mut self) -> Self {
        self.methods.sort_by(|a, b| a.name.cmp(&b.name));
        self
    }
}

impl AgentTypeSchema {
    pub fn normalized(mut self) -> Self {
        self.methods.sort_by(|a, b| a.name.cmp(&b.name));
        self.dependencies
            .sort_by(|a, b| a.type_name.cmp(&b.type_name));
        self.dependencies = self
            .dependencies
            .into_iter()
            .map(AgentDependencySchema::normalized)
            .collect();
        self.config.sort_by(|a, b| a.path.cmp(&b.path));
        self
    }

    pub fn normalized_vec(mut agent_types: Vec<Self>) -> Vec<Self> {
        agent_types.sort_by(|a, b| a.type_name.cmp(&b.type_name));
        agent_types.into_iter().map(Self::normalized).collect()
    }

    /// Validates semantic constraints of the agent type, including stream
    /// placement and definitions that are not reachable from an allowed use.
    pub fn validate(&self) -> Result<(), String> {
        http::validate(self).map_err(|error| error.to_string())?;
        if self.mode == AgentMode::Ephemeral {
            if matches!(self.snapshotting, Snapshotting::Enabled(_)) {
                return Err(format!(
                    "Agent type '{}' is ephemeral and declares snapshotting, but ephemeral agents \
                     take no snapshots. Remove the snapshotting option or make the agent durable.",
                    self.type_name
                ));
            }
            for method in &self.methods {
                if method.read_only.is_some() {
                    return Err(format!(
                        "Agent type '{}' is ephemeral but method '{}' is marked as read-only. \
                         Read-only methods have no benefit on ephemeral agents (no shared state to read from). \
                         Remove the read-only marker or make the agent durable.",
                        self.type_name, method.name
                    ));
                }
            }
        }
        validate_agent_type_placement(self).map_err(|errors| {
            errors
                .into_iter()
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
                .join("; ")
        })?;
        validate_schema_definitions(&self.type_name, None, &self.schema, &self.methods)?;
        validate_metadata(
            &self.type_name,
            None,
            &self.schema,
            &self.constructor,
            &self.methods,
        )?;
        for dependency in &self.dependencies {
            validate_schema_definitions(
                &self.type_name,
                Some(&dependency.type_name),
                &dependency.schema,
                &dependency.methods,
            )?;
            validate_metadata(
                &self.type_name,
                Some(&dependency.type_name),
                &dependency.schema,
                &dependency.constructor,
                &dependency.methods,
            )?;
        }
        #[cfg(feature = "full")]
        crate::schema::config::ConfigSchema::from_declarations(
            &self.schema,
            &self.config,
            &crate::schema::config::ConfigOrigin {
                file: format!("<{}>", self.type_name).into(),
                path: vec!["config".into()],
                layer: "code".into(),
                package: None,
            },
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    }
}

/// Rejects malformed JSON examples and misplaced or invalid shape roles.
/// Hosts render examples and decode values by roles, so invalid metadata must
/// not deploy.
fn validate_metadata(
    agent: &AgentTypeName,
    dependency: Option<&str>,
    graph: &SchemaGraph,
    constructor: &AgentConstructorSchema,
    methods: &[AgentMethodSchema],
) -> Result<(), String> {
    let owner = dependency
        .map(|name| format!("dependency '{name}' "))
        .unwrap_or_default();
    let inputs = std::iter::once(("constructor".to_string(), &constructor.input_schema)).chain(
        methods
            .iter()
            .map(|method| (format!("method '{}'", method.name), &method.input_schema)),
    );
    let mut roots: Vec<(String, MetadataEnvelope, &SchemaType)> = Vec::new();
    for (place, input) in inputs {
        for field in input.fields() {
            roots.push((
                format!("{place} parameter '{}'", field.name),
                field.metadata.clone(),
                &field.schema,
            ));
        }
    }
    for method in methods {
        if let Some(output) = method.output_schema.schema() {
            roots.push((
                format!("method '{}' output", method.name),
                MetadataEnvelope::default(),
                output,
            ));
        }
    }
    for definition in &graph.defs {
        roots.push((
            format!("shared type definition '{}'", definition.id),
            MetadataEnvelope::default(),
            &definition.body,
        ));
    }
    for (place, field_metadata, ty) in roots {
        let mut errors: Vec<SchemaError> = Vec::new();
        if let Some(role @ (Role::StandardMultimodal | Role::TaskUpdate)) = &field_metadata.role {
            errors.push(SchemaError::MisplacedRole(role.clone()));
        }
        for example in &field_metadata.examples {
            if let Err(error) = serde_json::from_str::<serde_json::Value>(example) {
                errors.push(SchemaError::InvalidExample {
                    message: error.to_string(),
                });
            }
        }
        if let Err(found) = validate_root_type(graph, ty) {
            errors.extend(found.into_iter().filter(|error| {
                matches!(
                    error,
                    SchemaError::MisplacedRole(_)
                        | SchemaError::RoleShapeMismatch { .. }
                        | SchemaError::InvalidExample { .. }
                )
            }));
        }
        if let Some(error) = errors.first() {
            return Err(format!("Agent type '{agent}' {owner}{place}: {error}"));
        }
    }
    Ok(())
}

fn validate_schema_definitions(
    agent: &AgentTypeName,
    dependency: Option<&str>,
    graph: &SchemaGraph,
    methods: &[AgentMethodSchema],
) -> Result<(), String> {
    let owner = dependency
        .map(|name| format!("dependency '{name}' "))
        .unwrap_or_default();
    let method_definitions = methods
        .iter()
        .flat_map(|method| {
            let inputs = method
                .input_schema
                .fields()
                .iter()
                .filter(|field| matches!(field.source, FieldSource::UserSupplied))
                .map(|field| &field.schema);
            let output = method.output_schema.schema().into_iter();
            inputs.chain(output)
        })
        .flat_map(|root| reachable_defs(graph, root))
        .map(|definition| definition.id)
        .collect::<std::collections::HashSet<_>>();

    for definition in &graph.defs {
        if contains_future(&definition.body) {
            return Err(format!(
                "Agent type '{agent}' {owner}shared type definition '{}' contains the unsupported type 'future'",
                definition.id
            ));
        }
        if contains_stream_in_graph(graph, &definition.body)
            && !method_definitions.contains(&definition.id)
        {
            return Err(format!(
                "Agent type '{agent}' {owner}shared type definition '{}' contains a stream but is not reachable from a caller-supplied method input or method output",
                definition.id
            ));
        }
    }
    Ok(())
}

pub fn contains_stream_in_graph(graph: &SchemaGraph, ty: &SchemaType) -> bool {
    contains_stream(ty)
        || reachable_defs(graph, ty)
            .iter()
            .any(|definition| contains_stream(&definition.body))
}

fn contains_future(ty: &SchemaType) -> bool {
    match ty {
        SchemaType::Future { .. } => true,
        SchemaType::Record { fields, .. } => {
            fields.iter().any(|field| contains_future(&field.body))
        }
        SchemaType::Variant { cases, .. } => cases
            .iter()
            .filter_map(|case| case.payload.as_ref())
            .any(contains_future),
        SchemaType::Tuple { elements, .. } => elements.iter().any(contains_future),
        SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
            contains_future(element)
        }
        SchemaType::Map { key, value, .. } => contains_future(key) || contains_future(value),
        SchemaType::Option { inner, .. } => contains_future(inner),
        SchemaType::Result { spec, .. } => {
            spec.ok.as_deref().is_some_and(contains_future)
                || spec.err.as_deref().is_some_and(contains_future)
        }
        SchemaType::Union { spec, .. } => spec
            .branches
            .iter()
            .any(|branch| contains_future(&branch.body)),
        SchemaType::Secret { spec, .. } => contains_future(&spec.inner),
        SchemaType::Stream { inner, .. } => inner.as_deref().is_some_and(contains_future),
        SchemaType::Ref { .. }
        | SchemaType::Bool { .. }
        | SchemaType::S8 { .. }
        | SchemaType::S16 { .. }
        | SchemaType::S32 { .. }
        | SchemaType::S64 { .. }
        | SchemaType::U8 { .. }
        | SchemaType::U16 { .. }
        | SchemaType::U32 { .. }
        | SchemaType::U64 { .. }
        | SchemaType::F32 { .. }
        | SchemaType::F64 { .. }
        | SchemaType::Char { .. }
        | SchemaType::String { .. }
        | SchemaType::Enum { .. }
        | SchemaType::Flags { .. }
        | SchemaType::Text { .. }
        | SchemaType::Binary { .. }
        | SchemaType::Path { .. }
        | SchemaType::Url { .. }
        | SchemaType::Uuid { .. }
        | SchemaType::Json { .. }
        | SchemaType::Datetime { .. }
        | SchemaType::Duration { .. }
        | SchemaType::Quantity { .. }
        | SchemaType::QuotaToken { .. }
        | SchemaType::PermissionCard { .. } => false,
    }
}

fn contains_stream(ty: &SchemaType) -> bool {
    match ty {
        SchemaType::Stream { .. } => true,
        SchemaType::Record { fields, .. } => {
            fields.iter().any(|field| contains_stream(&field.body))
        }
        SchemaType::Variant { cases, .. } => cases
            .iter()
            .filter_map(|case| case.payload.as_ref())
            .any(contains_stream),
        SchemaType::Tuple { elements, .. } => elements.iter().any(contains_stream),
        SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
            contains_stream(element)
        }
        SchemaType::Map { key, value, .. } => contains_stream(key) || contains_stream(value),
        SchemaType::Option { inner, .. } => contains_stream(inner),
        SchemaType::Result { spec, .. } => {
            spec.ok.as_deref().is_some_and(contains_stream)
                || spec.err.as_deref().is_some_and(contains_stream)
        }
        SchemaType::Union { spec, .. } => spec
            .branches
            .iter()
            .any(|branch| contains_stream(&branch.body)),
        SchemaType::Secret { spec, .. } => contains_stream(&spec.inner),
        SchemaType::Future { inner, .. } => inner.as_deref().is_some_and(contains_stream),
        SchemaType::Ref { .. }
        | SchemaType::Bool { .. }
        | SchemaType::S8 { .. }
        | SchemaType::S16 { .. }
        | SchemaType::S32 { .. }
        | SchemaType::S64 { .. }
        | SchemaType::U8 { .. }
        | SchemaType::U16 { .. }
        | SchemaType::U32 { .. }
        | SchemaType::U64 { .. }
        | SchemaType::F32 { .. }
        | SchemaType::F64 { .. }
        | SchemaType::Char { .. }
        | SchemaType::String { .. }
        | SchemaType::Enum { .. }
        | SchemaType::Flags { .. }
        | SchemaType::Text { .. }
        | SchemaType::Binary { .. }
        | SchemaType::Path { .. }
        | SchemaType::Url { .. }
        | SchemaType::Uuid { .. }
        | SchemaType::Json { .. }
        | SchemaType::Datetime { .. }
        | SchemaType::Duration { .. }
        | SchemaType::Quantity { .. }
        | SchemaType::QuotaToken { .. }
        | SchemaType::PermissionCard { .. } => false,
    }
}

/// `wasmtime`-generated bindings for the shared `golem:agent/common@2.0.0`
/// interface (the schema-based agent model) and the `golem:api/retry@1.5.0`
/// retry-policy types. The worker-executor's `preview2` bindgen remaps
/// `golem:agent/common@2.0.0` onto these types so the host and `golem-common`
/// share one definition. This is the single agent bindgen in the workspace.
#[cfg(feature = "full")]
pub mod bindings {
    wasmtime::component::bindgen!({
          path: "wit",
          world: "golem-common-schema",
          imports: {
            default: async | trappable,
          },
          exports: { default: async },
          require_store_data_send: true,
          anyhow: true,
          with: {
            "golem:core/types@2.0.0": golem_schema::schema::wit::wire,
            "golem:core/http@2.0.0": golem_schema::http::wit::wire,
            "golem:tool/common@0.1.0": golem_schema::schema::tool::wit::wire,
          },
          wasmtime_crate: ::wasmtime
    });
}

/// Conversions between the recursive in-memory agent schema types in this
/// module and the flat, index-based `golem:agent/common@2.0.0` wire bindings
/// in [`bindings`].
#[cfg(feature = "full")]
pub mod wit;

pub mod http;

#[cfg(test)]
mod tests;

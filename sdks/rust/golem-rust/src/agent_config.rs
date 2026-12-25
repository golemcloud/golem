// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::golem_agentic::golem::agent::common::AgentConfigSource;
use crate::golem_agentic::golem::agent::host::get_config_value;
use crate::schema::wit::direct::{self, FromWire, WireSchema};
use crate::schema::wit::wire;
use crate::schema::{SchemaGraph, SchemaType, SchemaValue, SecretSpec};
use crate::secrets::{GuestSecretHandle, MacAlgorithm, MacSignature};
use heck::ToLowerCamelCase;
use std::collections::HashSet;
use std::marker::PhantomData;

pub use crate::bindings::golem::secrets::types::SecretError;
pub use crate::golem_agentic::golem::agent::host::ConfigValueError;

#[derive(Clone)]
pub struct ExtendedAgentConfigDeclaration {
    pub source: AgentConfigSource,
    pub path: Vec<String>,
    pub value_type: SchemaGraph,
    /// Native static data. An absent default differs from an option-none value.
    pub default_value: Option<SchemaValue>,
}

#[derive(Debug)]
pub enum SecretAccessError {
    Config(ConfigValueError),
    Reveal(SecretError),
    VerifyMac(SecretError),
}

pub struct Config<T>(PhantomData<T>);

impl<T> Default for Config<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Config<T> {
    /// Creates a config handle.
    ///
    /// Agents receive `Config<T>` through `#[agent_config]` constructor injection,
    /// which registers the agent's config metadata. Oplog processors declare their
    /// installation config separately and construct the handle to read it.
    pub fn new() -> Self {
        Self(PhantomData)
    }

    /// Loads the whole config on each call. Code defaults are resolved by the host,
    /// not used as a fallback for a failed read.
    pub fn get(&self) -> Result<T, ConfigValueError>
    where
        T: ConfigSchema,
    {
        T::load(&[])
    }

    pub fn config_entries() -> Vec<ExtendedAgentConfigDeclaration>
    where
        T: ConfigSchema,
    {
        T::describe_config(&[])
    }

    pub fn wire_config_entries(
        builder: &mut crate::schema::wit::direct::WireSchemaBuilder,
    ) -> Vec<crate::golem_agentic::golem::agent::common::AgentConfigDeclaration>
    where
        T: ConfigSchema,
    {
        T::describe_wire_config(&[], builder)
    }
}

pub trait ConfigSchema: Sized {
    /// Version of this type that can be used to get a remote
    /// agent instance using rpc.
    type RpcType: IntoRpcConfigParam;

    fn describe_config(path: &[String]) -> Vec<ExtendedAgentConfigDeclaration>;
    fn describe_wire_config(
        path: &[String],
        builder: &mut crate::schema::wit::direct::WireSchemaBuilder,
    ) -> Vec<crate::golem_agentic::golem::agent::common::AgentConfigDeclaration>;
    fn load(path: &[String]) -> Result<Self, ConfigValueError>;
}

/// Builds the config-only projection without changing the type's ordinary wire schema.
#[doc(hidden)]
pub fn config_schema<T: WireSchema>() -> wire::SchemaGraph {
    project_config_schema(direct::schema::<T>()).unwrap_or_else(|error| {
        panic!(
            "invalid config schema for {}: {error}",
            std::any::type_name::<T>()
        )
    })
}

fn project_config_schema(native: wire::SchemaGraph) -> Result<wire::SchemaGraph, String> {
    use wire::{DiscriminatorRule, SchemaTypeBody};

    fn name(name: &mut String, names: &mut HashSet<String>, kind: &str) -> Result<(), String> {
        let canonical = name.to_lower_camel_case();
        if canonical.is_empty() || !names.insert(canonical.clone()) {
            return Err(format!(
                "invalid or duplicate canonical config {kind} name `{name}` after lowerCamelCase normalization"
            ));
        }
        *name = canonical;
        Ok(())
    }

    let mut projected = native.clone();
    for definition in &mut projected.defs {
        // Config and method roots can use the same Rust type with different field names.
        definition.id = format!("golem.config<{}>", definition.id);
    }
    for node in &mut projected.type_nodes {
        let mut names = HashSet::new();
        match &mut node.body {
            SchemaTypeBody::RecordType(fields) => {
                for field in fields {
                    if field.name.starts_with('$') {
                        return Err("config schema field names cannot start with '$'".to_string());
                    }
                    name(&mut field.name, &mut names, "record field")?;
                }
            }
            SchemaTypeBody::EnumType(cases) => {
                for case in cases {
                    name(case, &mut names, "enum case")?;
                }
            }
            SchemaTypeBody::VariantType(cases) => {
                for case in cases {
                    name(&mut case.name, &mut names, "variant case")?;
                }
            }
            SchemaTypeBody::UnionType(spec) => {
                for branch in &mut spec.branches {
                    match &mut branch.discriminator {
                        DiscriminatorRule::FieldEquals(field) => {
                            field.field_name = field.field_name.to_lower_camel_case();
                        }
                        DiscriminatorRule::FieldAbsent(field) => {
                            *field = field.to_lower_camel_case();
                        }
                        _ => {}
                    }
                }
            }
            SchemaTypeBody::BoolType
            | SchemaTypeBody::S8Type(_)
            | SchemaTypeBody::S16Type(_)
            | SchemaTypeBody::S32Type(_)
            | SchemaTypeBody::S64Type(_)
            | SchemaTypeBody::U8Type(_)
            | SchemaTypeBody::U16Type(_)
            | SchemaTypeBody::U32Type(_)
            | SchemaTypeBody::U64Type(_)
            | SchemaTypeBody::F32Type(_)
            | SchemaTypeBody::F64Type(_)
            | SchemaTypeBody::CharType
            | SchemaTypeBody::StringType
            | SchemaTypeBody::FlagsType(_)
            | SchemaTypeBody::TupleType(_)
            | SchemaTypeBody::ListType(_)
            | SchemaTypeBody::FixedListType(_)
            | SchemaTypeBody::MapType(_)
            | SchemaTypeBody::OptionType(_)
            | SchemaTypeBody::ResultType(_)
            | SchemaTypeBody::RefType(_)
            | SchemaTypeBody::TextType(_)
            | SchemaTypeBody::BinaryType(_)
            | SchemaTypeBody::PathType(_)
            | SchemaTypeBody::UrlType(_)
            | SchemaTypeBody::UuidType
            | SchemaTypeBody::JsonType
            | SchemaTypeBody::DatetimeType
            | SchemaTypeBody::DurationType
            | SchemaTypeBody::QuantityType(_)
            | SchemaTypeBody::SecretType(_)
            | SchemaTypeBody::QuotaTokenType(_)
            | SchemaTypeBody::PermissionCardType(_)
            | SchemaTypeBody::FutureType(_)
            | SchemaTypeBody::StreamType(_) => {}
        }
    }

    fn examples(
        metadata: &mut wire::MetadataEnvelope,
        root: wire::TypeNodeIndex,
        native: &wire::SchemaGraph,
        projected: &wire::SchemaGraph,
    ) -> Result<(), String> {
        use crate::schema::render::{from_untrusted_json_value, to_json_value};
        use crate::schema::validation::validate_value;

        if metadata.examples.is_empty() {
            return Ok(());
        }
        let mut source = native.clone();
        source.root = root;
        let source = crate::decode_schema_graph(&source).map_err(|error| error.to_string())?;
        let mut target = projected.clone();
        target.root = root;
        let target = crate::decode_schema_graph(&target).map_err(|error| error.to_string())?;
        for example in &mut metadata.examples {
            let json = serde_json::from_str(example).map_err(|error| error.to_string())?;
            let value = from_untrusted_json_value(&source, &source.root, &json)
                .map_err(|error| format!("invalid config schema example: {error}"))?;
            validate_value(&target, &target.root, &value)
                .map_err(|errors| format!("{errors:?}"))?;
            *example = to_json_value(&target, &target.root, &value)
                .map_err(|error| error.to_string())?
                .to_string();
        }
        Ok(())
    }

    let target = projected.clone();
    for (index, node) in projected.type_nodes.iter_mut().enumerate() {
        examples(
            &mut node.metadata,
            index as wire::TypeNodeIndex,
            &native,
            &target,
        )?;
        match &mut node.body {
            SchemaTypeBody::RecordType(fields) => {
                for field in fields {
                    examples(&mut field.metadata, field.body, &native, &target)?;
                }
            }
            SchemaTypeBody::VariantType(cases) => {
                for case in cases {
                    if let Some(payload) = case.payload {
                        examples(&mut case.metadata, payload, &native, &target)?;
                    }
                }
            }
            SchemaTypeBody::UnionType(spec) => {
                for branch in &mut spec.branches {
                    examples(&mut branch.metadata, branch.body, &native, &target)?;
                }
            }
            _ => {}
        }
    }
    Ok(projected)
}

/// Appends a config projection in an arena that may also contain ordinary method schemas.
#[doc(hidden)]
pub fn append_config_schema<T: WireSchema>(
    builder: &mut direct::WireSchemaBuilder,
) -> wire::TypeNodeIndex {
    fn append(
        graph: &wire::SchemaGraph,
        index: wire::TypeNodeIndex,
        builder: &mut direct::WireSchemaBuilder,
        claimant: &'static str,
    ) -> wire::TypeNodeIndex {
        use direct::WireSchemaReservation;
        use wire::SchemaTypeBody::*;

        let mut node = graph.type_nodes[index as usize].clone();
        if let RefType(definition) = &node.body {
            let definition = &graph.defs[*definition as usize];
            let (index, reservation) =
                builder.reserve_nominal(definition.id.clone(), definition.name.clone(), claimant);
            match reservation {
                WireSchemaReservation::Fresh => {
                    let body = append(graph, definition.body, builder, claimant);
                    builder.commit(index, body);
                }
                WireSchemaReservation::Occupied => {
                    let checkpoint = builder.begin_candidate(index);
                    let body = append(graph, definition.body, builder, claimant);
                    builder.verify_candidate(checkpoint, index, body);
                }
                WireSchemaReservation::Recursive => {}
            }
            return builder.push_with_metadata(RefType(index), node.metadata);
        }
        let mut child = |index| append(graph, index, builder, claimant);
        match &mut node.body {
            RecordType(fields) => {
                for field in fields {
                    field.body = child(field.body);
                }
            }
            VariantType(cases) => {
                for case in cases {
                    case.payload = case.payload.map(&mut child);
                }
            }
            TupleType(elements) => {
                for element in elements {
                    *element = child(*element);
                }
            }
            ListType(element) | OptionType(element) => *element = child(*element),
            FixedListType(spec) => spec.element = child(spec.element),
            MapType(spec) => {
                spec.key = child(spec.key);
                spec.value = child(spec.value);
            }
            ResultType(spec) => {
                spec.ok = spec.ok.map(&mut child);
                spec.err = spec.err.map(&mut child);
            }
            UnionType(spec) => {
                for branch in &mut spec.branches {
                    branch.body = child(branch.body);
                }
            }
            SecretType(spec) => spec.inner = child(spec.inner),
            FutureType(inner) | StreamType(inner) => *inner = inner.map(&mut child),
            RefType(_) => unreachable!("references are appended before their children"),
            BoolType
            | S8Type(_)
            | S16Type(_)
            | S32Type(_)
            | S64Type(_)
            | U8Type(_)
            | U16Type(_)
            | U32Type(_)
            | U64Type(_)
            | F32Type(_)
            | F64Type(_)
            | CharType
            | StringType
            | EnumType(_)
            | FlagsType(_)
            | TextType(_)
            | BinaryType(_)
            | PathType(_)
            | UrlType(_)
            | UuidType
            | JsonType
            | DatetimeType
            | DurationType
            | QuantityType(_)
            | QuotaTokenType(_)
            | PermissionCardType(_) => {}
        }
        builder.push_with_metadata(node.body, node.metadata)
    }
    let graph = config_schema::<T>();
    append(&graph, graph.root, builder, std::any::type_name::<T>())
}

#[doc(hidden)]
pub fn config_secret_schema_graph<T: WireSchema>() -> SchemaGraph {
    let inner_graph =
        crate::decode_schema_graph(&config_schema::<T>()).expect("invalid config secret schema");
    SchemaGraph {
        defs: inner_graph.defs,
        root: SchemaType::secret(SecretSpec {
            inner: Box::new(inner_graph.root),
            category: None,
        }),
    }
}

/// Validates and exports data for a derived static config default.
#[doc(hidden)]
pub fn static_config_default<T: WireSchema>(
    json: &str,
) -> Result<crate::schema::SchemaValue, String> {
    use crate::schema::render::from_untrusted_json_value;
    use crate::schema::validation::{validate_graph, validate_value};
    use crate::schema::wit::wire::SchemaTypeBody;

    let wire = project_config_schema(direct::schema::<T>())?;
    for node in &wire.type_nodes {
        match &node.body {
            SchemaTypeBody::SecretType(_)
            | SchemaTypeBody::QuotaTokenType(_)
            | SchemaTypeBody::PermissionCardType(_)
            | SchemaTypeBody::StreamType(_)
            | SchemaTypeBody::FutureType(_) => {
                return Err(
                    "code defaults contain static data, not capabilities, streams or futures"
                        .to_string(),
                );
            }
            SchemaTypeBody::RecordType(fields)
                if fields.iter().any(|field| field.name.starts_with('$')) =>
            {
                return Err("config schema field names cannot start with '$'".to_string());
            }
            _ => {}
        }
    }
    let graph = crate::decode_schema_graph(&wire).map_err(|error| error.to_string())?;
    validate_graph(&graph).map_err(|errors| format!("{errors:?}"))?;
    let json = serde_json::from_str(json).map_err(|error| error.to_string())?;
    let value =
        from_untrusted_json_value(&graph, &graph.root, &json).map_err(|error| error.to_string())?;
    validate_value(&graph, &graph.root, &value).map_err(|errors| format!("{errors:?}"))?;
    Ok(value)
}

impl ConfigSchema for () {
    type RpcType = ();

    fn describe_config(_path: &[String]) -> Vec<ExtendedAgentConfigDeclaration> {
        Vec::new()
    }

    fn describe_wire_config(
        _path: &[String],
        _builder: &mut crate::schema::wit::direct::WireSchemaBuilder,
    ) -> Vec<crate::golem_agentic::golem::agent::common::AgentConfigDeclaration> {
        Vec::new()
    }

    fn load(_path: &[String]) -> Result<Self, ConfigValueError> {
        Ok(())
    }
}

impl IntoRpcConfigParam for () {
    fn into_rpc_param(
        self,
        _path: &[String],
    ) -> Vec<crate::golem_agentic::golem::agent::common::TypedAgentConfigValue> {
        Vec::new()
    }
}

#[doc(hidden)]
pub trait IntoRpcConfigParam: Sized {
    fn into_rpc_param(
        self,
        path: &[String],
    ) -> Vec<crate::golem_agentic::golem::agent::common::TypedAgentConfigValue>;
}

pub struct Secret<T> {
    path: Vec<String>,
    config_type: PhantomData<T>,
}

impl<T> Secret<T> {
    pub fn new(path: Vec<String>) -> Self {
        Self {
            path,
            config_type: PhantomData::<T>,
        }
    }

    pub async fn get(&self) -> Result<T, SecretAccessError>
    where
        T: FromWire + WireSchema,
    {
        let handle = self.handle().map_err(SecretAccessError::Config)?;
        let borrowed = handle
            .borrow_handle()
            .expect("secret handle has already been transferred");
        let value =
            crate::bindings::golem::secrets::reveal::reveal(&borrowed, config_schema::<T>())
                .await
                .map_err(SecretAccessError::Reveal)?;
        Ok(direct::decode(value).expect("failed deserializing secret value"))
    }

    /// Checks the signature of `message` with the current value of this secret, without
    /// exposing the key to the agent. See [`crate::secrets::verify_mac`].
    pub async fn verify_mac(
        &self,
        algorithm: MacAlgorithm,
        message: impl Into<Vec<u8>>,
        signature: MacSignature<'_>,
    ) -> Result<bool, SecretAccessError>
    where
        T: WireSchema,
    {
        let handle = self.handle().map_err(SecretAccessError::Config)?;
        crate::secrets::verify_mac(&handle, algorithm, message, signature)
            .await
            .map_err(SecretAccessError::VerifyMac)
    }

    pub fn handle(&self) -> Result<GuestSecretHandle, ConfigValueError>
    where
        T: WireSchema,
    {
        let mut builder = direct::WireSchemaBuilder::default();
        let inner = append_config_schema::<T>(&mut builder);
        let root = builder.push(crate::schema::wit::wire::SchemaTypeBody::SecretType(
            crate::schema::wit::wire::SecretSpec {
                inner,
                category: None,
            },
        ));
        let value = get_config_value(&self.path, &builder.finish(root))?;
        Ok(direct::decode(value).expect("failed deserializing secret handle"))
    }
}

#[doc(hidden)]
pub trait InnerTypeHelper {
    type Type;
}

impl<T> InnerTypeHelper for Secret<T> {
    type Type = T;
}

impl<T> InnerTypeHelper for Config<T> {
    type Type = T;
}

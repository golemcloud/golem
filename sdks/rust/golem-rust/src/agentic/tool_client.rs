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

use std::cell::{OnceCell, RefCell};
use std::convert::Infallible;
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::future::Future;
#[cfg(test)]
use std::future::poll_fn;
use std::pin::Pin;
use std::rc::Rc;
#[cfg(test)]
use std::sync::Arc;
use std::task::{Context, Poll};
#[cfg(test)]
use std::task::{Wake, Waker};

use crate::TypedSchemaValue;
use crate::agentic::AmbientToolRpc;
use crate::agentic::DirectToolError;
use crate::agentic::InputStream;
use crate::bindings::golem::tool::host::{
    self, ToolOutput as HostToolOutput, ToolRpc as HostToolRpc, ToolStdin as HostToolStdin,
};
use crate::golem_agentic::golem::tool::host as agentic_host_api;
use crate::schema::validation::subtyping::is_equivalent_cross_graph;
use crate::schema::wit::wire::{RpcError as WitRpcError, ToolError as WitToolError};
use crate::schema::{FromSchema, FromSchemaError, IntoSchema};
use crate::tool::RawCustomToolError;

/// RPC-level failures reported while invoking a remote tool.
#[derive(Clone, Debug, PartialEq)]
pub enum RpcError {
    Protocol(String),
    Denied(String),
    NotFound(String),
    RemoteInternal(String),
    RemoteAgent(super::reflection::RemoteAgentError),
    Conflict(String),
    ReentrantCall(String),
    Cancelled,
    ResourceExhausted(String),
}

impl Display for RpcError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Protocol(message) => write!(f, "protocol error: {message}"),
            RpcError::Denied(message) => write!(f, "denied: {message}"),
            RpcError::NotFound(message) => write!(f, "not found: {message}"),
            RpcError::RemoteInternal(message) => write!(f, "remote internal error: {message}"),
            RpcError::RemoteAgent(error) => write!(f, "remote agent error: {error}"),
            RpcError::Conflict(message) => write!(f, "conflict: {message}"),
            RpcError::ReentrantCall(message) => write!(f, "reentrant call: {message}"),
            RpcError::Cancelled => write!(f, "cancelled"),
            RpcError::ResourceExhausted(message) => {
                write!(f, "resource exhausted: {message}")
            }
        }
    }
}

impl Error for RpcError {}

/// Failure returned by a typed tool client.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum ToolError<E> {
    Rpc(RpcError),
    RemoteTool(RemoteToolError),
    Tool(E),
    UnknownCustomError(RawCustomToolError),
    MalformedRemoteOutput(String),
}

/// A structural failure returned by the remote tool implementation.
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteToolError {
    InvalidToolName(String),
    InvalidCommandPath(Vec<String>),
    InvalidInput(String),
    ConstraintViolation(String),
    InvalidResult(String),
}

/// Generated marker for a tool trait method that is invokable as a command body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolLeafCommand;

/// Generated marker for a tool trait method that only grafts a subtree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolSubtreeCommand;

#[doc(hidden)]
pub struct OmittedSurface<const ID: u64>;

/// The generated standalone wire descriptor function of a tool definition.
#[doc(hidden)]
pub type WireToolDescriptorFn = fn(
    &crate::agentic::WireToolSchema,
) -> Result<
    crate::agentic::ExtendedToolType<crate::agentic::WireTypeRef>,
    crate::agentic::ToolBuildError,
>;

trait DirectInputEncoder {
    fn preflight(
        &self,
        preflight: &mut crate::schema::wit::direct::WirePreflight,
    ) -> Result<(), crate::schema::wit::direct::WireError>;
    fn prepare(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), crate::schema::wit::direct::WireError>> + '_>>;
    fn write(
        &self,
        writer: &mut crate::schema::wit::direct::WireWriter,
    ) -> Result<crate::schema::wit::wire::ValueNodeIndex, crate::schema::wit::direct::WireError>;
    fn schema(
        &self,
        builder: &mut crate::schema::wit::direct::WireSchemaBuilder,
    ) -> crate::schema::wit::wire::TypeNodeIndex;
}

impl<T: crate::schema::wit::direct::IntoWire + crate::schema::wit::direct::WireSchema>
    DirectInputEncoder for T
{
    fn preflight(
        &self,
        preflight: &mut crate::schema::wit::direct::WirePreflight,
    ) -> Result<(), crate::schema::wit::direct::WireError> {
        crate::schema::wit::direct::IntoWire::preflight(self, preflight)
    }
    fn prepare(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), crate::schema::wit::direct::WireError>> + '_>> {
        Box::pin(crate::schema::wit::direct::IntoWire::prepare_wire(self))
    }
    fn write(
        &self,
        writer: &mut crate::schema::wit::direct::WireWriter,
    ) -> Result<crate::schema::wit::wire::ValueNodeIndex, crate::schema::wit::direct::WireError>
    {
        crate::schema::wit::direct::IntoWire::write_wire(self, writer)
    }
    fn schema(
        &self,
        builder: &mut crate::schema::wit::direct::WireSchemaBuilder,
    ) -> crate::schema::wit::wire::TypeNodeIndex {
        T::append_schema(builder)
    }
}

#[derive(Clone)]
#[doc(hidden)]
pub struct DirectInputValue {
    pub name: String,
    pub aliases: Vec<String>,
    pub short: Option<char>,
    option_carrier: bool,
    encoder: Rc<dyn DirectInputEncoder>,
}

impl DirectInputValue {
    pub fn new<
        T: crate::schema::wit::direct::IntoWire + crate::schema::wit::direct::WireSchema + 'static,
    >(
        name: impl Into<String>,
        aliases: Vec<String>,
        short: Option<char>,
        value: T,
    ) -> Self {
        Self {
            name: name.into(),
            aliases,
            short,
            option_carrier: false,
            encoder: Rc::new(value),
        }
    }

    pub fn with_option_carrier(mut self, option_carrier: bool) -> Self {
        self.option_carrier = option_carrier;
        self
    }
}

#[doc(hidden)]
pub async fn encode_direct_tool_input(
    values: &[DirectInputValue],
    field_order: &[&str],
) -> Result<crate::schema::wit::wire::TypedSchemaValue, String> {
    use crate::schema::wit::direct::{
        WirePreflight, WireSchemaBuilder, WireWriter, empty_metadata,
    };
    let mut selected: Vec<&DirectInputValue> = Vec::new();
    for value in values {
        if let Some(previous) = selected
            .iter_mut()
            .find(|previous| previous.name == value.name)
        {
            *previous = value;
        } else {
            selected.push(value);
        }
    }
    selected.sort_by_key(|value| {
        field_order
            .iter()
            .position(|name| *name == value.name)
            .map(|index| index + 1)
            .unwrap_or(0)
    });
    let values = selected.as_slice();
    let mut preflight = WirePreflight::asynchronous();
    for value in values {
        value
            .encoder
            .preflight(&mut preflight)
            .map_err(|e| e.to_string())?;
    }
    for value in values {
        value.encoder.prepare().await.map_err(|e| e.to_string())?;
    }
    let mut schemas = WireSchemaBuilder::default();
    let mut fields = Vec::with_capacity(values.len());
    let mut encoded_are_options = Vec::with_capacity(values.len());
    for value in values {
        let mut metadata = empty_metadata();
        metadata.aliases = value.aliases.clone();
        let body = value.encoder.schema(&mut schemas);
        let body_is_option = matches!(
            schemas.resolve(body).map(|node| &node.body),
            Some(crate::schema::wit::wire::SchemaTypeBody::OptionType(_))
        );
        encoded_are_options.push(body_is_option);
        let body = if value.option_carrier && !body_is_option {
            schemas.push(crate::schema::wit::wire::SchemaTypeBody::OptionType(body))
        } else {
            body
        };
        fields.push(crate::schema::wit::wire::NamedFieldType {
            name: value.name.clone(),
            body,
            metadata,
        });
    }
    let schema_root = schemas.push(crate::schema::wit::wire::SchemaTypeBody::RecordType(fields));
    let graph = schemas.finish(schema_root);
    let mut writer = WireWriter::default();
    let mut indices = Vec::with_capacity(values.len());
    for (value, encoded_is_option) in values.iter().zip(encoded_are_options) {
        let index = value
            .encoder
            .write(&mut writer)
            .map_err(|e| e.to_string())?;
        indices.push(if value.option_carrier && !encoded_is_option {
            writer.push(crate::schema::wit::wire::SchemaValueNode::OptionValue(
                Some(index),
            ))
        } else {
            index
        });
    }
    let root = writer.push(crate::schema::wit::wire::SchemaValueNode::RecordValue(
        indices,
    ));
    Ok(crate::schema::wit::wire::TypedSchemaValue {
        graph,
        value: writer.finish(root),
    })
}

/// Encodes the input of a client whose published input schema can differ from
/// the Rust parameter types. With a descriptor, the record follows the
/// canonical input record schema of the selected command, built by the same
/// functions that the host uses on the published tool.
#[doc(hidden)]
pub async fn encode_direct_tool_input_with_descriptor(
    values: &[DirectInputValue],
    field_order: &[&str],
    descriptor: Option<WireToolDescriptorFn>,
    command_path: &[String],
) -> Result<crate::schema::wit::wire::TypedSchemaValue, String> {
    match descriptor {
        Some(descriptor) => {
            let model = descriptor_input_model(descriptor, command_path)?;
            encode_direct_tool_input_from_model(values, &model).await
        }
        None => encode_direct_tool_input(values, field_order).await,
    }
}

/// Encodes against the per-command schema builder generated for a standalone
/// refined client, without constructing the tool's command tree or outputs.
#[doc(hidden)]
pub async fn encode_direct_tool_input_with_schema(
    values: &[DirectInputValue],
    schema: fn() -> Result<Rc<ToolInputModel>, String>,
) -> Result<crate::schema::wit::wire::TypedSchemaValue, String> {
    let model = schema()?;
    encode_direct_tool_input_from_model(values, &model).await
}

struct DescriptorInputField {
    name: String,
    aliases: Vec<String>,
    body: crate::schema::wit::wire::TypeNodeIndex,
    is_option: bool,
}

/// The immutable canonical input schema shared by calls to a generated command.
#[doc(hidden)]
pub struct ToolInputModel {
    graph: crate::schema::wit::wire::SchemaGraph,
    fields: Vec<DescriptorInputField>,
}

impl ToolInputModel {
    /// Initializes a command's thread-local schema only after a successful build.
    #[doc(hidden)]
    pub fn cached(
        cache: &OnceCell<Rc<Self>>,
        build: fn() -> Result<
            crate::agentic::WireCanonicalInputModel,
            crate::agentic::ToolBuildError,
        >,
    ) -> Result<Rc<Self>, String> {
        if let Some(model) = cache.get() {
            return Ok(Rc::clone(model));
        }
        let model = build().map_err(|error| format!("tool input schema build failed: {error}"))?;
        let model = Rc::new(input_model(model)?);
        let _ = cache.set(Rc::clone(&model));
        Ok(model)
    }
}

impl DescriptorInputField {
    fn matches(&self, value: &DirectInputValue) -> bool {
        self.name == value.name
            || self.aliases.contains(&value.name)
            || value.aliases.contains(&self.name)
    }
}

type DescriptorInputModels = std::collections::HashMap<(usize, Vec<String>), Rc<ToolInputModel>>;

thread_local! {
    static DESCRIPTOR_INPUT_MODELS: RefCell<DescriptorInputModels> = RefCell::new(DescriptorInputModels::new());
}

fn descriptor_input_model(
    descriptor: WireToolDescriptorFn,
    command_path: &[String],
) -> Result<Rc<ToolInputModel>, String> {
    let key = (descriptor as usize, command_path.to_vec());
    if let Some(model) = DESCRIPTOR_INPUT_MODELS.with(|models| models.borrow().get(&key).cloned()) {
        return Ok(model);
    }
    let model = Rc::new(build_descriptor_input_model(descriptor, command_path)?);
    DESCRIPTOR_INPUT_MODELS.with(|models| models.borrow_mut().insert(key, Rc::clone(&model)));
    Ok(model)
}

fn build_descriptor_input_model(
    descriptor: WireToolDescriptorFn,
    command_path: &[String],
) -> Result<ToolInputModel, String> {
    let schema = crate::agentic::WireToolSchema::default();
    let tool =
        descriptor(&schema).map_err(|error| format!("tool descriptor build failed: {error}"))?;
    let model = tool.canonical_wire_input_model(&schema, command_path)?;
    input_model(model)
}

fn input_model(model: crate::agentic::WireCanonicalInputModel) -> Result<ToolInputModel, String> {
    use crate::schema::wit::wire::SchemaTypeBody;
    let graph = model.graph;
    let Some(SchemaTypeBody::RecordType(record)) =
        resolve_wire_type(&graph, graph.root).map(|node| &node.body)
    else {
        return Err("canonical tool input schema is not a record".to_string());
    };
    let fields = record
        .iter()
        .zip(model.aliases)
        .map(|(record_field, aliases)| DescriptorInputField {
            is_option: matches!(
                resolve_wire_type(&graph, record_field.body).map(|node| &node.body),
                Some(SchemaTypeBody::OptionType(_))
            ),
            name: record_field.name.clone(),
            aliases,
            body: record_field.body,
        })
        .collect();
    Ok(ToolInputModel { graph, fields })
}

fn resolve_wire_type(
    graph: &crate::schema::wit::wire::SchemaGraph,
    mut index: crate::schema::wit::wire::TypeNodeIndex,
) -> Option<&crate::schema::wit::wire::SchemaTypeNode> {
    for _ in 0..=graph.defs.len() {
        let node = graph.type_nodes.get(usize::try_from(index).ok()?)?;
        match node.body {
            crate::schema::wit::wire::SchemaTypeBody::RefType(definition) => {
                index = graph.defs.get(usize::try_from(definition).ok()?)?.body;
            }
            _ => return Some(node),
        }
    }
    None
}

async fn encode_direct_tool_input_from_model(
    values: &[DirectInputValue],
    model: &ToolInputModel,
) -> Result<crate::schema::wit::wire::TypedSchemaValue, String> {
    use crate::schema::wit::direct::{WirePreflight, WireSchemaBuilder, WireWriter};
    use crate::schema::wit::wire::{SchemaTypeBody, SchemaValueNode};
    let mut selected: Vec<&DirectInputValue> = Vec::new();
    for value in values {
        if let Some(previous) = selected
            .iter_mut()
            .find(|previous| previous.name == value.name)
        {
            *previous = value;
        } else {
            selected.push(value);
        }
    }
    let mut preflight = WirePreflight::asynchronous();
    for value in &selected {
        value
            .encoder
            .preflight(&mut preflight)
            .map_err(|e| e.to_string())?;
    }
    for value in &selected {
        value.encoder.prepare().await.map_err(|e| e.to_string())?;
    }

    let mut ordered: Vec<Option<&DirectInputValue>> = vec![None; model.fields.len()];
    for value in selected {
        let index = model
            .fields
            .iter()
            .position(|field| field.matches(value))
            .ok_or_else(|| {
                format!(
                    "tool input value `{}` matches no field of the selected command",
                    value.name
                )
            })?;
        if ordered[index].replace(value).is_some() {
            return Err(format!(
                "more than one tool input value matches field `{}`",
                model.fields[index].name
            ));
        }
    }

    let mut writer = WireWriter::default();
    let mut indices = Vec::with_capacity(model.fields.len());
    for (field, value) in model.fields.iter().zip(ordered) {
        let value = value.ok_or_else(|| format!("missing tool input field `{}`", field.name))?;
        let mut schemas = WireSchemaBuilder::default();
        let own_schema = value.encoder.schema(&mut schemas);
        let own_is_option = matches!(
            schemas.resolve(own_schema).map(|node| &node.body),
            Some(SchemaTypeBody::OptionType(_))
        );
        let index = value
            .encoder
            .write(&mut writer)
            .map_err(|e| e.to_string())?;
        indices.push(if field.is_option && !own_is_option {
            writer.push(SchemaValueNode::OptionValue(Some(index)))
        } else {
            index
        });
    }
    let root = writer.push(SchemaValueNode::RecordValue(indices.clone()));
    let mut value = writer.finish(root);
    for (field, index) in model.fields.iter().zip(indices) {
        conform_wire_value(&mut value.value_nodes, &model.graph, field.body, index)?;
    }
    Ok(crate::schema::wit::wire::TypedSchemaValue {
        graph: model.graph.clone(),
        value,
    })
}

/// Rewrites value nodes whose Rust encoding differs from the node the schema
/// requires. A `string` value becomes a `text` value where the schema says
/// `text`. Refinements of every other kind restrict the type only, so their
/// value nodes stay unchanged.
fn conform_wire_value(
    nodes: &mut [crate::schema::wit::wire::SchemaValueNode],
    graph: &crate::schema::wit::wire::SchemaGraph,
    ty: crate::schema::wit::wire::TypeNodeIndex,
    value: crate::schema::wit::wire::ValueNodeIndex,
) -> Result<(), String> {
    use crate::schema::wit::wire::{SchemaTypeBody, SchemaValueNode, TextValuePayload};
    let ty = &resolve_wire_type(graph, ty)
        .ok_or("tool input schema node is out of bounds")?
        .body;
    let node = usize::try_from(value)
        .ok()
        .and_then(|index| nodes.get_mut(index))
        .ok_or("tool input value node is out of bounds")?;
    let children = match (ty, &*node) {
        (SchemaTypeBody::TextType(_), SchemaValueNode::StringValue(_)) => {
            let SchemaValueNode::StringValue(text) =
                std::mem::replace(node, SchemaValueNode::BoolValue(false))
            else {
                unreachable!("the node was matched as a string value");
            };
            *node = SchemaValueNode::TextValue(TextValuePayload {
                text,
                language: None,
            });
            return Ok(());
        }
        (SchemaTypeBody::OptionType(inner), SchemaValueNode::OptionValue(Some(child))) => {
            (*inner, vec![*child])
        }
        (SchemaTypeBody::ListType(item), SchemaValueNode::ListValue(items)) => {
            (*item, items.clone())
        }
        (SchemaTypeBody::FixedListType(spec), SchemaValueNode::FixedListValue(items)) => {
            (spec.element, items.clone())
        }
        _ => return Ok(()),
    };
    let (item, items) = children;
    for child in items {
        conform_wire_value(nodes, graph, item, child)?;
    }
    Ok(())
}

impl<E: Display> Display for ToolError<E> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::Rpc(error) => error.fmt(f),
            ToolError::RemoteTool(error) => write!(f, "remote tool error: {error}"),
            ToolError::Tool(error) => error.fmt(f),
            ToolError::UnknownCustomError(error) => {
                write!(f, "unknown custom tool error `{}`", error.name)
            }
            ToolError::MalformedRemoteOutput(message) => {
                write!(f, "malformed remote tool output: {message}")
            }
        }
    }
}

impl<E: Error + 'static> Error for ToolError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ToolError::Rpc(error) => Some(error),
            ToolError::RemoteTool(error) => Some(error),
            ToolError::Tool(error) => Some(error),
            ToolError::UnknownCustomError(_) => None,
            ToolError::MalformedRemoteOutput(_) => None,
        }
    }
}

impl Display for RemoteToolError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteToolError::InvalidToolName(name) => write!(f, "invalid tool name `{name}`"),
            RemoteToolError::InvalidCommandPath(path) => {
                write!(f, "invalid command path `{}`", path.join(" "))
            }
            RemoteToolError::InvalidInput(message) => write!(f, "invalid input: {message}"),
            RemoteToolError::ConstraintViolation(message) => {
                write!(f, "constraint violation: {message}")
            }
            RemoteToolError::InvalidResult(message) => write!(f, "invalid result: {message}"),
        }
    }
}

impl Error for RemoteToolError {}

/// Decoded successful result of `tool-rpc.invoke-and-await`.
#[derive(Clone)]
pub struct InvocationResult {
    pub result: Option<TypedSchemaValue>,
}

/// Direct wire completion used by generated typed clients.
#[derive(Clone)]
pub struct DirectInvocationResult {
    pub snapshot: Rc<crate::schema::wit::direct::WireSnapshot>,
    pub root: Option<crate::schema::wit::wire::ValueNodeIndex>,
}

pub fn decode_direct_result_value<T: crate::schema::wit::direct::FromWire, E>(
    result: DirectInvocationResult,
) -> Result<T, ToolError<E>> {
    let root = result
        .root
        .ok_or_else(|| tool_protocol_error("tool result did not contain a value"))?;
    let mut reader = result.snapshot.reader();
    let value = T::read_wire(&mut reader, root).map_err(|e| tool_protocol_error(e.to_string()))?;
    reader
        .finish()
        .map_err(|e| tool_protocol_error(e.to_string()))?;
    Ok(value)
}

pub fn decode_direct_result_empty<E>(result: DirectInvocationResult) -> Result<(), ToolError<E>> {
    if result.root.is_some() {
        Err(tool_protocol_error(
            "tool result unexpectedly contained a value",
        ))
    } else {
        Ok(())
    }
}

pub async fn invoke_and_await_direct<E: DirectToolError, R: ToolRpcClient>(
    rpc: &R,
    command_path: &[String],
    input: crate::schema::wit::wire::TypedSchemaValue,
    stdin: Option<R::Stdin>,
    stdout: Option<R::Stdout>,
    stderr: Option<R::Stderr>,
) -> Result<DirectInvocationResult, ToolError<E>> {
    invoke_and_await_direct_with_error_decoder(
        rpc,
        command_path,
        input,
        stdin,
        stdout,
        stderr,
        E::recognizes_error_name,
        E::from_direct_error_reader,
    )
    .await
}

pub async fn invoke_and_await_direct_with_error_decoder<E, R: ToolRpcClient>(
    rpc: &R,
    command_path: &[String],
    input: crate::schema::wit::wire::TypedSchemaValue,
    stdin: Option<R::Stdin>,
    stdout: Option<R::Stdout>,
    stderr: Option<R::Stderr>,
    recognizes_error: fn(&str) -> bool,
    decode_error: impl Fn(
        &str,
        &mut crate::schema::wit::direct::WireReader,
        i32,
    ) -> Result<Option<E>, String>,
) -> Result<DirectInvocationResult, ToolError<E>> {
    let result = rpc
        .invoke_and_await_tool(command_path, input, stdin, stdout, stderr)
        .await
        .map_err(|error| {
            decode_cached_direct_error(cache_direct_error(error, recognizes_error), &decode_error)
        })?;
    decode_direct_wire_invocation_result(result)
}

pub async fn invoke_and_await_direct_infallible<R: ToolRpcClient>(
    rpc: &R,
    command_path: &[String],
    input: crate::schema::wit::wire::TypedSchemaValue,
    stdin: Option<R::Stdin>,
    stdout: Option<R::Stdout>,
    stderr: Option<R::Stderr>,
) -> Result<DirectInvocationResult, ToolError<Infallible>> {
    let result = rpc
        .invoke_and_await_tool(command_path, input, stdin, stdout, stderr)
        .await
        .map_err(map_infallible_rpc_error)?;
    decode_direct_wire_invocation_result(result)
}

fn decode_direct_wire_invocation_result<E>(
    result: host::InvocationResult,
) -> Result<DirectInvocationResult, ToolError<E>> {
    if result.stdout.is_some() || result.stderr.is_some() {
        return Err(tool_protocol_error(
            "tool result unexpectedly contained an embedded output stream",
        ));
    }
    Ok(direct_invocation_result(
        result.result.map(|result| result.value),
    ))
}

fn direct_invocation_result(
    value: Option<crate::schema::wit::wire::SchemaValueTree>,
) -> DirectInvocationResult {
    let (root, nodes) = match value {
        Some(value) => (Some(value.root), value.value_nodes),
        None => (None, Vec::new()),
    };
    DirectInvocationResult {
        root,
        snapshot: Rc::new(crate::schema::wit::direct::WireSnapshot::new(nodes)),
    }
}

/// The result that a client expects of one tool command. All handles of the command share it, so
/// its schema crosses the component boundary once, when a handle first awaits a result.
#[doc(hidden)]
#[derive(Clone)]
pub struct ToolResultDecoder(Rc<ToolResultDecoderState>);

struct ToolResultDecoderState {
    expected: Box<dyn Fn() -> Option<crate::schema::wit::wire::SchemaGraph>>,
    raw: OnceCell<crate::bindings::golem::agent::host::ToolResultDecoder>,
}

impl std::fmt::Debug for ToolResultDecoder {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolResultDecoder").finish_non_exhaustive()
    }
}

impl ToolResultDecoder {
    /// `expected` returns the declared result, or `None` for a command that declares none.
    pub fn new(
        expected: impl Fn() -> Option<crate::schema::wit::wire::SchemaGraph> + 'static,
    ) -> Self {
        Self(Rc::new(ToolResultDecoderState {
            expected: Box::new(expected),
            raw: OnceCell::new(),
        }))
    }

    pub(crate) fn raw(&self) -> &crate::bindings::golem::agent::host::ToolResultDecoder {
        self.0.raw.get_or_init(|| {
            crate::bindings::golem::agent::host::ToolResultDecoder::new(
                (self.0.expected)().as_ref(),
            )
        })
    }
}

/// Decodes a structured invocation result and pairs it with its independently
/// acquired stdout stream.
pub fn decode_result_with_stdout<T: FromSchema + IntoSchema, E>(
    result: InvocationResult,
    stdout: InputStream,
) -> Result<(T, InputStream), ToolError<E>> {
    let value = decode_expected_value(result.result)?;
    Ok((value, stdout))
}

/// Decodes an invocation result declared to carry a value.
pub fn decode_result_value<T: FromSchema + IntoSchema, E>(
    result: InvocationResult,
) -> Result<T, ToolError<E>> {
    decode_expected_value(result.result)
}

/// Validates a stdout-only structured terminal and returns its independently
/// acquired stream.
pub fn decode_result_stdout_only<E>(
    result: InvocationResult,
    stdout: InputStream,
) -> Result<InputStream, ToolError<E>> {
    expect_no_value(result.result)?;
    Ok(stdout)
}

/// Decodes an invocation result declared to carry no value.
pub fn decode_result_empty<E>(result: InvocationResult) -> Result<(), ToolError<E>> {
    expect_no_value(result.result)
}

fn decode_expected_value<T: FromSchema + IntoSchema, E>(
    value: Option<TypedSchemaValue>,
) -> Result<T, ToolError<E>> {
    let value = expect_value(value)?;
    let expected = crate::schema::try_into_schema_graph::<T>()
        .map_err(|error| protocol_error(error.to_string()))?;
    if !is_equivalent_cross_graph(
        value.graph(),
        &value.graph().root,
        &expected,
        &expected.root,
    ) {
        return Err(protocol_error(
            "tool result schema does not match the expected result schema".to_string(),
        ));
    }
    T::from_value(value.value()).map_err(|error| protocol_error(error.to_string()))
}

/// Validates a custom error payload against the caller-owned error declaration before decoding it.
pub fn decode_declared_tool_error<E: super::ToolErrorSchema>(
    name: String,
    value: TypedSchemaValue,
) -> Result<Option<E>, String> {
    let cases = E::error_cases().map_err(|error| error.to_string())?;
    let Some(case) = cases.iter().find(|case| case.name == name) else {
        return Ok(None);
    };
    match &case.payload {
        Some(expected) => {
            if !is_equivalent_cross_graph(
                value.graph(),
                &value.graph().root,
                expected,
                &expected.root,
            ) {
                return Err(format!("custom error `{name}` has the wrong schema"));
            }
            crate::schema::validation::validate_value(expected, &expected.root, value.value())
                .map_err(|errors| {
                    errors
                        .into_iter()
                        .map(|error| error.to_string())
                        .collect::<Vec<_>>()
                        .join("; ")
                })?;
        }
        None if !matches!(value.value(), crate::SchemaValue::Tuple { elements } if elements.is_empty()) =>
        {
            return Err(format!("custom error `{name}` has an unexpected payload"));
        }
        None => {}
    }
    E::from_error_payload_value(name, value)
}

/// Requires the declared result value to be present in an invocation result.
pub fn expect_value<E>(value: Option<TypedSchemaValue>) -> Result<TypedSchemaValue, ToolError<E>> {
    value.ok_or_else(|| protocol_error("tool result did not contain a value".to_string()))
}

/// Maps a client-side encode/decode failure message onto the protocol error
/// variant of [`ToolError`].
pub fn tool_protocol_error<E>(message: impl Into<String>) -> ToolError<E> {
    protocol_error(message.into())
}

/// Rejects an invocation result that unexpectedly carries a value.
pub fn expect_no_value<E>(value: Option<TypedSchemaValue>) -> Result<(), ToolError<E>> {
    if value.is_some() {
        return Err(protocol_error(
            "tool result unexpectedly contained a value".to_string(),
        ));
    }
    Ok(())
}

/// Tool RPC resource types accepted by typed tool client helpers.
#[allow(async_fn_in_trait)]
pub trait ToolRpcClient {
    type Stdin;
    type Stdout;
    type Stderr;

    async fn invoke_and_await_function(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<Self::Stdin>,
        stdout: Option<Self::Stdout>,
        stderr: Option<Self::Stderr>,
    ) -> Result<host::InvocationResult, WitRpcError> {
        self.invoke_and_await_tool(command_path, input, stdin, stdout, stderr)
            .await
    }

    async fn invoke_and_await_tool(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<Self::Stdin>,
        stdout: Option<Self::Stdout>,
        stderr: Option<Self::Stderr>,
    ) -> Result<host::InvocationResult, WitRpcError>;
}

#[doc(hidden)]
pub trait StartedToolRpcClient {
    fn tool_rpc(&self) -> &agentic_host_api::ToolRpc;

    fn start_invoke_and_await_function(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<agentic_host_api::ToolStdin>,
        stdout: Option<agentic_host_api::ToolOutput>,
        stderr: Option<agentic_host_api::ToolOutput>,
    ) -> Pin<Box<dyn Future<Output = Result<host::InvocationResult, WitRpcError>>>> {
        self.start_invoke_and_await_tool(command_path, input, stdin, stdout, stderr)
    }

    fn start_invoke_and_await_tool(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<agentic_host_api::ToolStdin>,
        stdout: Option<agentic_host_api::ToolOutput>,
        stderr: Option<agentic_host_api::ToolOutput>,
    ) -> Pin<Box<dyn Future<Output = Result<host::InvocationResult, WitRpcError>>>>;
}

impl ToolRpcClient for HostToolRpc {
    type Stdin = HostToolStdin;
    type Stdout = HostToolOutput;
    type Stderr = HostToolOutput;

    async fn invoke_and_await_tool(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<Self::Stdin>,
        stdout: Option<Self::Stdout>,
        stderr: Option<Self::Stderr>,
    ) -> Result<host::InvocationResult, WitRpcError> {
        self.invoke_and_await(command_path.to_vec(), input, stdin, stdout, stderr)
            .await
    }
}

impl ToolRpcClient for AmbientToolRpc {
    type Stdin = agentic_host_api::ToolStdin;
    type Stdout = agentic_host_api::ToolOutput;
    type Stderr = agentic_host_api::ToolOutput;

    async fn invoke_and_await_tool(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<Self::Stdin>,
        stdout: Option<Self::Stdout>,
        stderr: Option<Self::Stderr>,
    ) -> Result<host::InvocationResult, WitRpcError> {
        self.inner
            .invoke_and_await(command_path.to_vec(), input, stdin, stdout, stderr)
            .await
    }
}

impl StartedToolRpcClient for AmbientToolRpc {
    fn tool_rpc(&self) -> &agentic_host_api::ToolRpc {
        &self.inner
    }

    fn start_invoke_and_await_tool(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<agentic_host_api::ToolStdin>,
        stdout: Option<agentic_host_api::ToolOutput>,
        stderr: Option<agentic_host_api::ToolOutput>,
    ) -> Pin<Box<dyn Future<Output = Result<host::InvocationResult, WitRpcError>>>> {
        self.inner
            .start_invoke_and_await_tool(command_path, input, stdin, stdout, stderr)
    }
}

impl ToolRpcClient for crate::golem_agentic::golem::tool::host::ToolRpc {
    type Stdin = crate::golem_agentic::golem::tool::host::ToolStdin;
    type Stdout = crate::golem_agentic::golem::tool::host::ToolOutput;
    type Stderr = crate::golem_agentic::golem::tool::host::ToolOutput;

    async fn invoke_and_await_tool(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<Self::Stdin>,
        stdout: Option<Self::Stdout>,
        stderr: Option<Self::Stderr>,
    ) -> Result<host::InvocationResult, WitRpcError> {
        self.invoke_and_await(command_path.to_vec(), input, stdin, stdout, stderr)
            .await
    }
}

impl StartedToolRpcClient for Rc<crate::golem_agentic::golem::tool::host::ToolRpc> {
    fn tool_rpc(&self) -> &agentic_host_api::ToolRpc {
        self
    }

    fn start_invoke_and_await_tool(
        &self,
        command_path: &[String],
        input: crate::schema::wit::wire::TypedSchemaValue,
        stdin: Option<agentic_host_api::ToolStdin>,
        stdout: Option<agentic_host_api::ToolOutput>,
        stderr: Option<agentic_host_api::ToolOutput>,
    ) -> Pin<Box<dyn Future<Output = Result<host::InvocationResult, WitRpcError>>>> {
        let rpc = Rc::clone(self);
        let command_path = command_path.to_vec();
        Box::pin(async move {
            rpc.invoke_and_await(command_path, input, stdin, stdout, stderr)
                .await
        })
    }
}

fn direct_tool_decoder<T, E>(
    decode: impl Fn(DirectInvocationResult) -> Result<T, ToolError<E>> + 'static,
    recognizes_error: fn(&str) -> bool,
    decode_error: impl Fn(
        &str,
        &mut crate::schema::wit::direct::WireReader,
        i32,
    ) -> Result<Option<E>, String>
    + 'static,
) -> impl Fn(super::reflection::ToolWireValue) -> Result<T, ToolError<E>> {
    move |value| {
        let value = value.map_err(|error| {
            decode_cached_direct_error(cache_direct_error(error, recognizes_error), &decode_error)
        })?;
        decode(direct_invocation_result(value))
    }
}

pub(crate) fn model_tool_decoder<T, E>(
    decode: impl Fn(InvocationResult) -> Result<T, ToolError<E>> + 'static,
    decode_error: impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String> + 'static,
) -> impl Fn(super::reflection::ToolWireResult) -> Result<T, ToolError<E>> {
    move |result| {
        let result = result.map_err(|error| map_rpc_error(error, &decode_error))?;
        decode(decode_wire_invocation_result(host::InvocationResult {
            result,
            stdout: None,
            stderr: None,
        })?)
    }
}

/// Decodes the value of a result whose schema the host checked against a [`ToolResultDecoder`].
pub(crate) fn model_tool_value_decoder<T, E>(
    decode: impl Fn(Option<crate::SchemaValue>) -> Result<T, ToolError<E>> + 'static,
    decode_error: impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String> + 'static,
) -> impl Fn(super::reflection::ToolWireValue) -> Result<T, ToolError<E>> {
    move |value| {
        let value = value
            .map_err(|error| map_rpc_error(error, &decode_error))?
            .map(crate::decode_schema_value)
            .transpose()
            .map_err(|error| protocol_error(format!("failed to decode tool result: {error}")))?;
        decode(value)
    }
}

/// Starts a top-level tool invocation, or schedules it when `at` is set.
pub(crate) async fn accept_tool_invocation<E>(
    rpc: &agentic_host_api::ToolRpc,
    at: Option<crate::ScheduledTime>,
    path: &[String],
    input: &TypedSchemaValue,
    stdin: Option<InputStream>,
    decode_error: &impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String>,
) -> Result<crate::bindings::golem::agent::host::Invocation, ToolError<E>> {
    let input = crate::encode_typed_schema_value_async(input)
        .await
        .map_err(|error| tool_protocol_error(error.to_string()))?;
    let raw = match at {
        Some(at) => rpc.schedule(at, path.to_vec(), input).await,
        None => {
            rpc.trigger(path.to_vec(), input, stdin.map(pump_tool_stdin))
                .await
        }
    }
    .map_err(|error| map_rpc_error(error, decode_error))?;
    // Both bindings import the same `invocation` resource, so its handle moves between them.
    Ok(unsafe { crate::bindings::golem::agent::host::Invocation::from_handle(raw.take_handle()) })
}

/// Rebuilds a typed tool handle without starting or resolving its target.
#[doc(hidden)]
pub fn tool_invocation<T: 'static, E: 'static>(
    id: &super::reflection::OwnedInvocationId,
    decoder: ToolResultDecoder,
    decode: impl Fn(DirectInvocationResult) -> Result<T, ToolError<E>> + 'static,
    recognizes_error: fn(&str) -> bool,
    decode_error: impl Fn(
        &str,
        &mut crate::schema::wit::direct::WireReader,
        i32,
    ) -> Result<Option<E>, String>
    + 'static,
) -> super::reflection::Invocation<Result<T, ToolError<E>>> {
    super::reflection::Invocation::from_tool_value(
        super::reflection::raw_invocation(id),
        decoder,
        direct_tool_decoder(decode, recognizes_error, decode_error),
    )
    .expect("an owned invocation ID is already validated")
}

/// Durably accepts a top-level tool invocation using already encoded input.
#[doc(hidden)]
pub async fn trigger_tool_invocation_direct_input<T: 'static, E: 'static>(
    rpc: &impl StartedToolRpcClient,
    command_path: &[String],
    input: crate::schema::wit::wire::TypedSchemaValue,
    stdin: Option<InputStream>,
    decoder: ToolResultDecoder,
    decode: impl Fn(DirectInvocationResult) -> Result<T, ToolError<E>> + 'static,
    recognizes_error: fn(&str) -> bool,
    decode_error: impl Fn(
        &str,
        &mut crate::schema::wit::direct::WireReader,
        i32,
    ) -> Result<Option<E>, String>
    + 'static,
) -> Result<super::reflection::Invocation<Result<T, ToolError<E>>>, ToolError<E>> {
    let raw = rpc
        .tool_rpc()
        .trigger(command_path.to_vec(), input, stdin.map(pump_tool_stdin))
        .await
        .map_err(|error| {
            decode_cached_direct_error(cache_direct_error(error, recognizes_error), &decode_error)
        })?;
    let raw =
        unsafe { crate::bindings::golem::agent::host::Invocation::from_handle(raw.take_handle()) };
    super::reflection::Invocation::from_tool_value(
        raw,
        decoder,
        direct_tool_decoder(decode, recognizes_error, decode_error),
    )
    .map_err(|error| tool_protocol_error(error.to_string()))
}

/// Durably accepts structured tool work for a target-owned deadline.
#[doc(hidden)]
pub async fn schedule_tool_invocation_direct_input<T: 'static, E: 'static>(
    rpc: &impl StartedToolRpcClient,
    at: crate::ScheduledTime,
    command_path: &[String],
    input: crate::schema::wit::wire::TypedSchemaValue,
    decoder: ToolResultDecoder,
    decode: impl Fn(DirectInvocationResult) -> Result<T, ToolError<E>> + 'static,
    recognizes_error: fn(&str) -> bool,
    decode_error: impl Fn(
        &str,
        &mut crate::schema::wit::direct::WireReader,
        i32,
    ) -> Result<Option<E>, String>
    + 'static,
) -> Result<super::reflection::Invocation<Result<T, ToolError<E>>>, ToolError<E>> {
    let raw = rpc
        .tool_rpc()
        .schedule(at, command_path.to_vec(), input)
        .await
        .map_err(|error| {
            decode_cached_direct_error(cache_direct_error(error, recognizes_error), &decode_error)
        })?;
    let raw =
        unsafe { crate::bindings::golem::agent::host::Invocation::from_handle(raw.take_handle()) };
    super::reflection::Invocation::from_tool_value(
        raw,
        decoder,
        direct_tool_decoder(decode, recognizes_error, decode_error),
    )
    .map_err(|error| tool_protocol_error(error.to_string()))
}

/// Invokes a tool and decodes remote custom errors with a generated error decoder.
pub async fn invoke_and_await<E, R: ToolRpcClient>(
    rpc: &R,
    command_path: &[String],
    input: &TypedSchemaValue,
    stdin: Option<R::Stdin>,
    stdout: Option<R::Stdout>,
    stderr: Option<R::Stderr>,
    decode_error: impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String>,
) -> Result<InvocationResult, ToolError<E>> {
    invoke_and_await_with_error_decoder(
        rpc,
        command_path,
        input,
        stdin,
        stdout,
        stderr,
        decode_error,
    )
    .await
}

/// Invokes a tool whose remote custom-error payload is directly encoded as `E`.
pub async fn invoke_and_await_payload_error<E: FromSchema, R: ToolRpcClient>(
    rpc: &R,
    command_path: &[String],
    input: &TypedSchemaValue,
    stdin: Option<R::Stdin>,
    stdout: Option<R::Stdout>,
    stderr: Option<R::Stderr>,
) -> Result<InvocationResult, ToolError<E>> {
    invoke_and_await_with_error_decoder(
        rpc,
        command_path,
        input,
        stdin,
        stdout,
        stderr,
        decode_custom_tool_error::<E>,
    )
    .await
}

async fn invoke_and_await_with_error_decoder<E, R: ToolRpcClient>(
    rpc: &R,
    command_path: &[String],
    input: &TypedSchemaValue,
    stdin: Option<R::Stdin>,
    stdout: Option<R::Stdout>,
    stderr: Option<R::Stderr>,
    decode_error: impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String>,
) -> Result<InvocationResult, ToolError<E>> {
    let input = crate::encode_typed_schema_value_async(input)
        .await
        .map_err(|error| protocol_error(format!("failed to encode tool input: {error}")))?;
    let result = rpc
        .invoke_and_await_tool(command_path, input, stdin, stdout, stderr)
        .await
        .map_err(|error| map_rpc_error(error, &decode_error))?;

    decode_wire_invocation_result(result)
}

/// Invokes a zero-error tool and treats remote custom errors as protocol failures.
pub async fn invoke_and_await_infallible<R: ToolRpcClient>(
    rpc: &R,
    command_path: &[String],
    input: &TypedSchemaValue,
    stdin: Option<R::Stdin>,
    stdout: Option<R::Stdout>,
    stderr: Option<R::Stderr>,
) -> Result<InvocationResult, ToolError<Infallible>> {
    let input = crate::encode_typed_schema_value_async(input)
        .await
        .map_err(|error| protocol_error(format!("failed to encode tool input: {error}")))?;
    let result = rpc
        .invoke_and_await_tool(command_path, input, stdin, stdout, stderr)
        .await
        .map_err(map_infallible_rpc_error)?;

    decode_wire_invocation_result(result)
}

pub(crate) fn map_rpc_error<E>(
    error: WitRpcError,
    decode_error: &(impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String> + ?Sized),
) -> ToolError<E> {
    match error {
        WitRpcError::ProtocolError(message) => ToolError::Rpc(RpcError::Protocol(message)),
        WitRpcError::Denied(message) => ToolError::Rpc(RpcError::Denied(message)),
        WitRpcError::NotFound(message) => ToolError::Rpc(RpcError::NotFound(message)),
        WitRpcError::RemoteInternalError(message) => {
            ToolError::Rpc(RpcError::RemoteInternal(message))
        }
        WitRpcError::RemoteToolError(error) => map_remote_tool_error(error, decode_error),
        WitRpcError::RemoteAgentError(error) => ToolError::Rpc(RpcError::RemoteAgent(
            super::reflection::remote_agent_error(error),
        )),
        WitRpcError::Conflict(message) => ToolError::Rpc(RpcError::Conflict(message)),
        WitRpcError::ReentrantCall(message) => ToolError::Rpc(RpcError::ReentrantCall(message)),
        WitRpcError::Cancelled(_) => ToolError::Rpc(RpcError::Cancelled),
        WitRpcError::ResourceExhausted(message) => {
            ToolError::Rpc(RpcError::ResourceExhausted(message))
        }
    }
}

fn map_infallible_rpc_error<E>(error: WitRpcError) -> ToolError<E> {
    map_rpc_error(error, &|_, _| Ok(None))
}

async fn join<A, B>(left: impl Future<Output = A>, right: impl Future<Output = B>) -> (A, B) {
    struct Join<L, R, A, B> {
        left: Option<Pin<Box<L>>>,
        right: Option<Pin<Box<R>>>,
        left_value: Option<A>,
        right_value: Option<B>,
    }
    impl<A, B, L: Future<Output = A>, R: Future<Output = B>> Future for Join<L, R, A, B> {
        type Output = (A, B);

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            // The futures remain pinned in their boxes; the surrounding fields
            // are never structurally pinned.
            let this = unsafe { self.get_unchecked_mut() };
            if this.left_value.is_none()
                && let Poll::Ready(value) = this.left.as_mut().unwrap().as_mut().poll(cx)
            {
                this.left = None;
                this.left_value = Some(value);
            }
            if this.right_value.is_none()
                && let Poll::Ready(value) = this.right.as_mut().unwrap().as_mut().poll(cx)
            {
                this.right = None;
                this.right_value = Some(value);
            }
            if this.left_value.is_some() && this.right_value.is_some() {
                Poll::Ready((
                    this.left_value.take().unwrap(),
                    this.right_value.take().unwrap(),
                ))
            } else {
                Poll::Pending
            }
        }
    }
    Join {
        left: Some(Box::pin(left)),
        right: Some(Box::pin(right)),
        left_value: None,
        right_value: None,
    }
    .await
}

async fn drive_left_until_right<A, B>(
    left: impl Future<Output = A>,
    right: impl Future<Output = B>,
) -> B {
    struct Drive<L, R> {
        left: Option<Pin<Box<L>>>,
        right: Pin<Box<R>>,
    }
    impl<A, B, L: Future<Output = A>, R: Future<Output = B>> Future for Drive<L, R> {
        type Output = B;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            // The futures remain pinned in their boxes; the surrounding fields
            // are never structurally pinned.
            let this = unsafe { self.get_unchecked_mut() };
            if let Some(left) = &mut this.left
                && left.as_mut().poll(cx).is_ready()
            {
                this.left = None;
            }
            this.right.as_mut().poll(cx)
        }
    }
    Drive {
        left: Some(Box::pin(left)),
        right: Box::pin(right),
    }
    .await
}

/// Transfers an idiomatic input stream to the host's directional stdin
/// attachment. The host boundary is required for error-bearing byte streams,
/// which cannot rendezvous between sibling futures in one Component Model task.
pub fn pump_tool_stdin(source: InputStream) -> agentic_host_api::ToolStdin {
    agentic_host_api::create_stdin_from_stream(source)
}

type CachedInvocationResult = Result<InvocationResult, ToolError<TypedSchemaValue>>;
type InvocationResultDriver =
    crate::tool::invocation_result::InvocationResultDriver<CachedInvocationResult>;
type Completion<T> = Rc<dyn Fn() -> Pin<Box<dyn Future<Output = T>>>>;

/// One readable output of a started tool invocation.
///
/// Reading this stream also drives the invocation's shared result observer so
/// output-only consumers can make progress for filesystem-capable tools.
pub struct ToolInvocationOutput {
    stream: Option<InputStream>,
    result: Completion<()>,
}

impl ToolInvocationOutput {
    pub async fn next(&mut self) -> Option<Result<Vec<u8>, agentic_host_api::ByteStreamFailure>> {
        let stream = self.stream.as_mut()?;
        drive_left_until_right((self.result)(), stream.next()).await
    }

    pub async fn collect(mut self) -> Vec<Result<Vec<u8>, agentic_host_api::ByteStreamFailure>> {
        let mut output = Vec::new();
        while let Some(item) = self.next().await {
            output.push(item);
        }
        output
    }

    /// Permanently closes only this output. Later reads return `None`.
    /// Dropping a pending `next()` future does not promise resumable delivery.
    pub fn close(&mut self) {
        self.stream = None;
    }
}

/// A started output-bearing tool call. Outputs, structured completion, and
/// cancellation are independent capabilities.
pub struct ToolInvocation<T, E> {
    pub stdout: Option<ToolInvocationOutput>,
    pub stderr: Option<ToolInvocationOutput>,
    cancel: futures::future::AbortHandle,
    result: Completion<Result<T, ToolError<E>>>,
    detach: Rc<dyn Fn()>,
}

impl<T, E> ToolInvocation<T, E> {
    /// Returns an independently owned structured-completion future. The
    /// output fields may be moved into concurrent consumers after this call.
    pub fn result(&self) -> impl Future<Output = Result<T, ToolError<E>>> + use<T, E> {
        (self.result)()
    }

    /// Permanently stops structured delivery without cancelling the invocation
    /// or closing outputs. Pending and future observers return a protocol error
    /// with the message `tool result delivery is detached`, not `Cancelled`.
    /// Already delivered capabilities remain owned by their recipients.
    pub fn detach_result(&self) {
        (self.detach)();
    }

    /// Cancels this nested call's native import. Unlike an accepted top-level
    /// `Invocation`, this call can be cancelled while it is running.
    pub fn cancel(&self) {
        self.cancel.abort();
    }

    /// Drives both outputs and structured completion concurrently.
    pub async fn collect(self) -> CollectedToolInvocation<T, E> {
        let result = self.result();
        let collect_output = |mut output: Option<ToolInvocationOutput>| async move {
            let Some(ref mut output) = output else {
                return Ok(None);
            };
            let mut bytes = Vec::new();
            loop {
                match output.next().await {
                    None => return Ok(Some(bytes)),
                    Some(Ok(chunk)) => bytes.extend(chunk),
                    Some(Err(reason)) => return Err(reason),
                }
            }
        };
        let outputs = async {
            let stdout = collect_output(self.stdout);
            let stderr = collect_output(self.stderr);
            join(stdout, stderr).await
        };
        let (result, (stdout, stderr)) = join(result, outputs).await;
        CollectedToolInvocation {
            result,
            stdout,
            stderr,
        }
    }
}

pub struct CollectedToolInvocation<T, E> {
    pub result: Result<T, ToolError<E>>,
    pub stdout: Result<Option<Vec<u8>>, agentic_host_api::ByteStreamFailure>,
    pub stderr: Result<Option<Vec<u8>>, agentic_host_api::ByteStreamFailure>,
}

fn decode_wire_invocation_result<E>(
    result: host::InvocationResult,
) -> Result<InvocationResult, ToolError<E>> {
    let host::InvocationResult {
        result,
        stdout,
        stderr,
    } = result;
    if stdout.is_some() || stderr.is_some() {
        return Err(protocol_error(
            "tool result unexpectedly contained an embedded output stream".to_string(),
        ));
    }
    let result = result
        .map(crate::decode_typed_schema_value_owned)
        .transpose()
        .map_err(|error| protocol_error(format!("failed to decode tool result: {error}")))?;
    Ok(InvocationResult { result })
}

/// Starts an output-bearing invocation with a generated structured-result decoder.
pub async fn start_tool_invocation<T: 'static, E: 'static>(
    rpc: &impl StartedToolRpcClient,
    command_path: &[String],
    input: &TypedSchemaValue,
    stdin: Option<InputStream>,
    attach_stdout: bool,
    attach_stderr: bool,
    decode: impl Fn(InvocationResult) -> Result<T, ToolError<E>> + 'static,
    decode_error: impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String> + 'static,
) -> Result<ToolInvocation<T, E>, ToolError<E>> {
    let input = crate::encode_typed_schema_value_async(input)
        .await
        .map_err(|error| protocol_error(format!("failed to encode tool input: {error}")))?;
    let stdin = stdin.map(pump_tool_stdin);
    let (stdout_target, stdout) = if attach_stdout {
        let (target, stream) = agentic_host_api::create_output().await;
        (Some(target), Some(stream))
    } else {
        (None, None)
    };
    let (stderr_target, stderr) = if attach_stderr {
        let (target, stream) = agentic_host_api::create_output().await;
        (Some(target), Some(stream))
    } else {
        (None, None)
    };
    let future =
        rpc.start_invoke_and_await_tool(command_path, input, stdin, stdout_target, stderr_target);
    let (cancel, registration) = futures::future::AbortHandle::new_pair();
    let result = Rc::new(InvocationResultDriver::new(move || {
        Box::pin(async move {
            let result = futures::future::Abortable::new(future, registration)
                .await
                .map_err(|_| ToolError::Rpc(RpcError::Cancelled))?
                .map_err(|error| {
                    map_rpc_error(error, &|_, _| Ok::<Option<TypedSchemaValue>, String>(None))
                })?;
            decode_wire_invocation_result(result)
        })
    }));
    crate::agentic::spawn_local(Rc::clone(&result).drive());
    let stdout_drive = Rc::clone(&result);
    let stderr_drive = Rc::clone(&result);
    let decode = Rc::new(decode);
    let decode_error = Rc::new(decode_error);
    Ok(ToolInvocation {
        stdout: stdout.map(|stream| ToolInvocationOutput {
            stream: Some(stream),
            result: Rc::new(move || {
                let drive = Rc::clone(&stdout_drive);
                Box::pin(async move {
                    drive.drive().await;
                })
            }),
        }),
        stderr: stderr.map(|stream| ToolInvocationOutput {
            stream: Some(stream),
            result: Rc::new(move || {
                let drive = Rc::clone(&stderr_drive);
                Box::pin(async move {
                    drive.drive().await;
                })
            }),
        }),
        cancel,
        detach: Rc::new({
            let result = Rc::clone(&result);
            move || {
                result.detach();
            }
        }),
        result: Rc::new(move || {
            let result = Rc::clone(&result);
            let decode = Rc::clone(&decode);
            let decode_error = Rc::clone(&decode_error);
            Box::pin(async move {
                match result
                    .delivery()
                    .await
                    .ok_or_else(|| tool_protocol_error("tool result delivery is detached"))?
                {
                    Ok(value) => decode(value),
                    Err(ToolError::Rpc(error)) => Err(ToolError::Rpc(error)),
                    Err(ToolError::RemoteTool(error)) => Err(ToolError::RemoteTool(error)),
                    Err(ToolError::MalformedRemoteOutput(error)) => {
                        Err(ToolError::MalformedRemoteOutput(error))
                    }
                    Err(ToolError::Tool(value)) => match decode_error(String::new(), value) {
                        Ok(Some(error)) => Err(ToolError::Tool(error)),
                        Ok(None) => {
                            Err(tool_protocol_error("custom tool error is missing its name"))
                        }
                        Err(message) => Err(tool_protocol_error(message)),
                    },
                    Err(ToolError::UnknownCustomError(error)) => {
                        match error
                            .payload()
                            .and_then(|payload| decode_error(error.name.clone(), payload.clone()))
                        {
                            Ok(Some(error)) => Err(ToolError::Tool(error)),
                            Ok(None) => Err(ToolError::UnknownCustomError(error)),
                            Err(message) => Err(tool_protocol_error(message)),
                        }
                    }
                }
            })
        }),
    })
}

/// Starts an invocation from an already encoded direct wire input.
#[doc(hidden)]
pub async fn start_tool_invocation_direct_input<T: 'static, E: 'static>(
    rpc: &impl StartedToolRpcClient,
    command_path: &[String],
    input: crate::schema::wit::wire::TypedSchemaValue,
    stdin: Option<InputStream>,
    attach_stdout: bool,
    attach_stderr: bool,
    decode: impl Fn(DirectInvocationResult) -> Result<T, ToolError<E>> + 'static,
    recognizes_error: fn(&str) -> bool,
    decode_error: impl Fn(
        &str,
        &mut crate::schema::wit::direct::WireReader,
        i32,
    ) -> Result<Option<E>, String>
    + 'static,
) -> Result<ToolInvocation<T, E>, ToolError<E>> {
    let stdin = stdin.map(pump_tool_stdin);
    let (stdout_target, stdout) = if attach_stdout {
        let (target, stream) = agentic_host_api::create_output().await;
        (Some(target), Some(stream))
    } else {
        (None, None)
    };
    let (stderr_target, stderr) = if attach_stderr {
        let (target, stream) = agentic_host_api::create_output().await;
        (Some(target), Some(stream))
    } else {
        (None, None)
    };
    let future =
        rpc.start_invoke_and_await_tool(command_path, input, stdin, stdout_target, stderr_target);
    let (cancel, registration) = futures::future::AbortHandle::new_pair();
    let result = Rc::new(crate::tool::invocation_result::InvocationResultDriver::new(
        move || {
            Box::pin(async move {
                let result = futures::future::Abortable::new(future, registration)
                    .await
                    .map_err(|_| ToolError::Rpc(RpcError::Cancelled))?
                    .map_err(|error| cache_direct_error(error, recognizes_error))?;
                decode_direct_wire_invocation_result(result)
            })
        },
    ));
    crate::agentic::spawn_local(Rc::clone(&result).drive());
    let stdout_drive = Rc::clone(&result);
    let stderr_drive = Rc::clone(&result);
    let decode = Rc::new(decode);
    let decode_error = Rc::new(decode_error);
    Ok(ToolInvocation {
        stdout: stdout.map(|stream| ToolInvocationOutput {
            stream: Some(stream),
            result: Rc::new(move || {
                let drive = Rc::clone(&stdout_drive);
                Box::pin(async move {
                    drive.drive().await;
                })
            }),
        }),
        stderr: stderr.map(|stream| ToolInvocationOutput {
            stream: Some(stream),
            result: Rc::new(move || {
                let drive = Rc::clone(&stderr_drive);
                Box::pin(async move {
                    drive.drive().await;
                })
            }),
        }),
        cancel,
        detach: Rc::new({
            let result = Rc::clone(&result);
            move || {
                result.detach();
            }
        }),
        result: Rc::new(move || {
            let result = Rc::clone(&result);
            let decode = Rc::clone(&decode);
            let decode_error = Rc::clone(&decode_error);
            Box::pin(async move {
                match result
                    .delivery()
                    .await
                    .ok_or_else(|| tool_protocol_error("tool result delivery is detached"))?
                {
                    Ok(value) => decode(value),
                    Err(error) => Err(decode_cached_direct_error(error, &*decode_error)),
                }
            })
        }),
    })
}

#[derive(Clone)]
struct DirectErrorPayload {
    name: String,
    value: DirectInvocationResult,
}

fn cache_direct_error(
    error: WitRpcError,
    recognizes: fn(&str) -> bool,
) -> ToolError<DirectErrorPayload> {
    match error {
        WitRpcError::RemoteToolError(WitToolError::CustomError(error))
            if recognizes(&error.name) =>
        {
            ToolError::Tool(DirectErrorPayload {
                name: error.name,
                value: DirectInvocationResult {
                    root: Some(error.payload.value.root),
                    snapshot: Rc::new(crate::schema::wit::direct::WireSnapshot::new(
                        error.payload.value.value_nodes,
                    )),
                },
            })
        }
        WitRpcError::RemoteToolError(WitToolError::CustomError(error)) => {
            ToolError::UnknownCustomError(RawCustomToolError::from_wire(error.name, error.payload))
        }
        other => map_infallible_rpc_error(other),
    }
}

fn decode_cached_direct_error<E>(
    error: ToolError<DirectErrorPayload>,
    decode: &impl Fn(
        &str,
        &mut crate::schema::wit::direct::WireReader,
        i32,
    ) -> Result<Option<E>, String>,
) -> ToolError<E> {
    match error {
        ToolError::Rpc(error) => ToolError::Rpc(error),
        ToolError::RemoteTool(error) => ToolError::RemoteTool(error),
        ToolError::MalformedRemoteOutput(error) => ToolError::MalformedRemoteOutput(error),
        ToolError::UnknownCustomError(error) => ToolError::UnknownCustomError(error),
        ToolError::Tool(error) => {
            let mut reader = error.value.snapshot.reader();
            match decode(&error.name, &mut reader, error.value.root.unwrap()) {
                Ok(Some(value)) => match reader.finish() {
                    Ok(()) => ToolError::Tool(value),
                    Err(error) => tool_protocol_error(error.to_string()),
                },
                Ok(None) => tool_protocol_error("declared custom tool error was not decoded"),
                Err(message) => tool_protocol_error(message),
            }
        }
    }
}

fn map_remote_tool_error<E>(
    error: WitToolError,
    decode_error: &(impl Fn(String, TypedSchemaValue) -> Result<Option<E>, String> + ?Sized),
) -> ToolError<E> {
    match error {
        WitToolError::Cancelled => ToolError::Rpc(RpcError::Cancelled),
        WitToolError::CustomError(error) => match decode_custom_tool_error_value(error.payload) {
            Ok(value) => match decode_error(error.name.clone(), value.clone()) {
                Ok(Some(error)) => ToolError::Tool(error),
                Ok(None) => ToolError::UnknownCustomError(RawCustomToolError::from_payload(
                    error.name, value,
                )),
                Err(message) => ToolError::Rpc(RpcError::Protocol(message)),
            },
            Err(message) => ToolError::Rpc(RpcError::Protocol(message)),
        },
        WitToolError::InvalidToolName(name) => {
            ToolError::RemoteTool(RemoteToolError::InvalidToolName(name))
        }
        WitToolError::InvalidCommandPath(path) => {
            ToolError::RemoteTool(RemoteToolError::InvalidCommandPath(path))
        }
        WitToolError::InvalidInput(message) => {
            ToolError::RemoteTool(RemoteToolError::InvalidInput(message))
        }
        WitToolError::ConstraintViolation(message) => {
            ToolError::RemoteTool(RemoteToolError::ConstraintViolation(message))
        }
        WitToolError::InvalidResult(message) => {
            ToolError::RemoteTool(RemoteToolError::InvalidResult(message))
        }
    }
}

fn decode_custom_tool_error<E: FromSchema>(
    _name: String,
    value: TypedSchemaValue,
) -> Result<Option<E>, String> {
    E::from_value(value.value())
        .map(Some)
        .map_err(format_from_schema_error)
}

fn decode_custom_tool_error_value(
    value: crate::schema::wit::wire::TypedSchemaValue,
) -> Result<TypedSchemaValue, String> {
    crate::decode_typed_schema_value_owned(value)
        .map_err(|error| format!("failed to decode remote tool error: {error}"))
}

fn format_from_schema_error(error: FromSchemaError) -> String {
    format!("failed to decode remote tool error: {error}")
}

fn protocol_error<E>(message: String) -> ToolError<E> {
    ToolError::Rpc(RpcError::Protocol(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::wit::wire::CustomToolError;
    use crate::{FromSchema, IntoSchema, IntoTypedSchemaValue};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_r::test;

    #[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
    enum CliError {
        Usage(String),
    }

    #[derive(
        Clone,
        Debug,
        Eq,
        PartialEq,
        IntoSchema,
        FromSchema,
        crate::IntoWire,
        crate::FromWire,
        crate::WireSchema,
    )]
    struct CallerPayload {
        message: String,
    }

    #[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
    struct RemotePayload {
        message: String,
    }

    #[derive(Clone, Debug, Eq, PartialEq, crate::ToolError)]
    enum DeclaredError {
        #[tool_error(kind = "usage-error", exit_code = 2)]
        Usage(CallerPayload),
    }

    fn declared_error() -> ToolError<DeclaredError> {
        ToolError::Tool(DeclaredError::Usage(CallerPayload {
            message: "selected".to_string(),
        }))
    }

    #[test]
    fn collection_preserves_each_result_and_output_outcome() {
        let collected = CollectedToolInvocation::<(), _> {
            result: Err(declared_error()),
            stdout: Err(agentic_host_api::ByteStreamFailure::ResourceExhausted),
            stderr: Ok(Some(vec![2, 3])),
        };
        match collected.result {
            Err(ToolError::Tool(DeclaredError::Usage(payload))) => {
                assert_eq!(payload.message, "selected")
            }
            _ => panic!("structured error must remain independently observable"),
        }
        assert!(matches!(
            collected.stdout,
            Err(agentic_host_api::ByteStreamFailure::ResourceExhausted)
        ));
        assert!(matches!(collected.stderr, Ok(Some(bytes)) if bytes == vec![2, 3]));
    }

    #[test]
    fn generated_result_decoder_accepts_resolved_graph_equivalence() {
        let value = RemotePayload {
            message: "ok".to_string(),
        }
        .into_typed_schema_value()
        .unwrap();
        assert_eq!(
            decode_result_value::<CallerPayload, Infallible>(InvocationResult {
                result: Some(value),
            })
            .unwrap(),
            CallerPayload {
                message: "ok".to_string(),
            }
        );
    }

    #[test]
    fn generated_error_decoder_accepts_resolved_graph_equivalence() {
        let value = RemotePayload {
            message: "bad".to_string(),
        }
        .into_typed_schema_value()
        .unwrap();
        assert_eq!(
            decode_declared_tool_error::<DeclaredError>("usage".to_string(), value).unwrap(),
            Some(DeclaredError::Usage(CallerPayload {
                message: "bad".to_string(),
            }))
        );
    }

    #[test]
    async fn direct_completion_observers_decode_non_clone_values_without_models() {
        use crate::schema::wit::{direct, wire};
        struct ResultOnly(u32);
        impl direct::FromWire for ResultOnly {
            fn read_wire(
                reader: &mut direct::WireReader,
                index: i32,
            ) -> Result<Self, direct::WireError> {
                u32::read_wire(reader, index).map(Self)
            }
        }
        let count = Rc::new(Cell::new(0));
        let source = Rc::clone(&count);
        let driver = Rc::new(crate::tool::invocation_result::InvocationResultDriver::new(
            move || {
                source.set(source.get() + 1);
                Box::pin(async {
                    decode_direct_wire_invocation_result::<Infallible>(host::InvocationResult {
                        result: Some(wire::TypedSchemaValue {
                            graph: direct::schema::<u32>(),
                            value: direct::encode(&83u32).unwrap(),
                        }),
                        stdout: None,
                        stderr: None,
                    })
                })
            },
        ));
        let (first, second) = join(Rc::clone(&driver).wait(), Rc::clone(&driver).wait()).await;
        for result in [first, second, Rc::clone(&driver).wait().await] {
            assert_eq!(
                decode_direct_result_value::<ResultOnly, Infallible>(result.unwrap())
                    .unwrap()
                    .0,
                83
            );
        }
        assert_eq!(count.get(), 1);
    }

    #[test]
    async fn captured_input_preserves_names_aliases_and_affine_preflight() {
        let first = DirectInputValue::new("verbose", vec!["v".into()], None, true);
        let second =
            DirectInputValue::new("pattern", vec!["query".into()], None, "needle".to_string());
        let mut input = crate::agentic::DirectToolInput::new(
            encode_direct_tool_input(&[first, second], &["pattern", "verbose"])
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(input.take::<String>("query").unwrap(), "needle");
        assert!(input.take::<bool>("v").unwrap());
        input.finish().unwrap();

        type MaybeString = Option<String>;
        let aliased_option = DirectInputValue::new(
            "maybe",
            vec![],
            None,
            Some("present".to_string()) as MaybeString,
        )
        .with_option_carrier(true);
        let mut input = crate::agentic::DirectToolInput::new(
            encode_direct_tool_input(&[aliased_option], &["maybe"])
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            input.take::<MaybeString>("maybe").unwrap(),
            Some("present".to_string())
        );
        input.finish().unwrap();

        use crate::schema::wit::{GuestSecretHandle, wire};
        let handle = GuestSecretHandle::new(unsafe { wire::Secret::from_handle(71) });
        let captured = DirectInputValue::new("secret", vec![], None, handle.clone());
        let alias = DirectInputValue::new("other", vec![], None, handle.clone());
        assert!(
            encode_direct_tool_input(&[captured, alias], &["secret", "other"])
                .await
                .is_err()
        );
        assert!(handle.is_present());
        assert_eq!(handle.take().unwrap().take_handle(), 71);
    }

    #[test]
    fn conform_wire_value_turns_string_values_into_text_where_the_schema_says_text() {
        use crate::schema::wit::direct::{WireSchemaBuilder, WireWriter};
        use crate::schema::wit::wire::{
            FixedListSpec, SchemaTypeBody, SchemaValueNode, TextRestrictions,
        };
        let text = || {
            SchemaTypeBody::TextType(TextRestrictions {
                languages: None,
                min_length: None,
                max_length: Some(8),
                regex: None,
            })
        };
        let mut schemas = WireSchemaBuilder::default();
        let top = schemas.push(text());
        let option_item = schemas.push(text());
        let option = schemas.push(SchemaTypeBody::OptionType(option_item));
        let list_item = schemas.push(text());
        let list = schemas.push(SchemaTypeBody::ListType(list_item));
        let fixed_item = schemas.push(text());
        let fixed = schemas.push(SchemaTypeBody::FixedListType(FixedListSpec {
            element: fixed_item,
            length: 1,
        }));
        let plain = schemas.push(SchemaTypeBody::StringType);
        let graph = schemas.finish(top);

        let mut writer = WireWriter::default();
        let string = |writer: &mut WireWriter, text: &str| {
            writer.push(SchemaValueNode::StringValue(text.to_string()))
        };
        let top_value = string(&mut writer, "top");
        let option_child = string(&mut writer, "inner");
        let option_value = writer.push(SchemaValueNode::OptionValue(Some(option_child)));
        let absent_value = writer.push(SchemaValueNode::OptionValue(None));
        let first = string(&mut writer, "first");
        let second = string(&mut writer, "second");
        let list_value = writer.push(SchemaValueNode::ListValue(vec![first, second]));
        let fixed_child = string(&mut writer, "fixed");
        let fixed_value = writer.push(SchemaValueNode::FixedListValue(vec![fixed_child]));
        let plain_value = string(&mut writer, "plain");
        let mut nodes = writer.finish(top_value).value_nodes;

        for (ty, value) in [
            (top, top_value),
            (option, option_value),
            (option, absent_value),
            (list, list_value),
            (fixed, fixed_value),
            (plain, plain_value),
        ] {
            conform_wire_value(&mut nodes, &graph, ty, value).unwrap();
        }

        let text_of = |index: i32| match &nodes[index as usize] {
            SchemaValueNode::TextValue(payload) if payload.language.is_none() => {
                Some(payload.text.as_str())
            }
            _ => None,
        };
        assert_eq!(text_of(top_value), Some("top"));
        assert_eq!(text_of(option_child), Some("inner"));
        assert_eq!(text_of(first), Some("first"));
        assert_eq!(text_of(second), Some("second"));
        assert_eq!(text_of(fixed_child), Some("fixed"));
        assert!(matches!(
            nodes[option_value as usize],
            SchemaValueNode::OptionValue(Some(child)) if child == option_child
        ));
        assert!(matches!(
            nodes[absent_value as usize],
            SchemaValueNode::OptionValue(None)
        ));
        assert!(matches!(
            &nodes[plain_value as usize],
            SchemaValueNode::StringValue(text) if text == "plain"
        ));
    }

    #[test]
    fn tool_rpc_errors_are_shared_with_oplog_bindings() {
        use crate::bindings::golem::api::oplog;

        let payload = "bad flag".to_string().into_typed_schema_value().unwrap();
        let error = WitRpcError::RemoteToolError(WitToolError::CustomError(CustomToolError {
            name: "usage".to_string(),
            payload: crate::encode_typed_schema_value(&payload).unwrap(),
        }));
        let error: host::RpcError = error;
        let error: agentic_host_api::RpcError = error;
        let recorded = oplog::ExternalToolResultParameters { result: Err(error) };
        let error = recorded.result.unwrap_err();
        let decoded = map_rpc_error(error, &|name, value| {
            assert_eq!(name, "usage");
            String::from_value(value.value())
                .map(CliError::Usage)
                .map(Some)
                .map_err(format_from_schema_error)
        });
        assert_eq!(
            decoded,
            ToolError::Tool(CliError::Usage("bad flag".to_string()))
        );

        let recorded = oplog::ToolInvocationResult {
            result: Some(crate::encode_typed_schema_value(&payload).unwrap()),
        };
        let value = crate::decode_typed_schema_value_owned(recorded.result.unwrap()).unwrap();
        assert_eq!(String::from_value(value.value()).unwrap(), "bad flag");
    }

    #[test]
    fn rpc_cancellation_and_resource_exhaustion_remain_distinct() {
        assert_eq!(
            map_infallible_rpc_error::<Infallible>(WitRpcError::Cancelled("cancelled".to_string())),
            ToolError::Rpc(RpcError::Cancelled)
        );
        assert_eq!(
            map_infallible_rpc_error::<Infallible>(WitRpcError::ResourceExhausted(
                "stdout limit".to_string()
            )),
            ToolError::Rpc(RpcError::ResourceExhausted("stdout limit".to_string()))
        );
    }

    #[test]
    fn custom_tool_error_payload_decodes_to_declared_error_variant() {
        let payload = "bad flag".to_string().into_typed_schema_value().unwrap();
        let wire_payload = crate::encode_typed_schema_value(&payload).unwrap();

        let decoded = map_remote_tool_error(
            WitToolError::CustomError(CustomToolError {
                name: "usage".to_string(),
                payload: wire_payload,
            }),
            &|name, value| {
                assert_eq!(name, "usage");
                String::from_value(value.value())
                    .map(CliError::Usage)
                    .map(Some)
                    .map_err(format_from_schema_error)
            },
        );

        assert_eq!(
            decoded,
            ToolError::Tool(CliError::Usage("bad flag".to_string()))
        );
    }

    #[test]
    fn direct_unknown_custom_error_defers_dynamic_payload_decoding() {
        use crate::schema::wit::{direct, wire};
        let cached = cache_direct_error(
            WitRpcError::RemoteToolError(WitToolError::CustomError(CustomToolError {
                name: "undeclared".to_string(),
                payload: wire::TypedSchemaValue {
                    graph: wire::SchemaGraph {
                        type_nodes: vec![],
                        defs: vec![],
                        root: -1,
                    },
                    value: direct::encode(&37u32).unwrap(),
                },
            })),
            |_| false,
        );
        let decoded: ToolError<Infallible> = decode_cached_direct_error(cached, &|_, _, _| {
            panic!("undeclared error must not enter the concrete decoder")
        });
        let ToolError::UnknownCustomError(error) = decoded else {
            panic!("unknown wire error was decoded eagerly")
        };
        assert_eq!(error.name, "undeclared");
        assert!(format!("{error:?}").contains("undeclared"));
        let other_observer = error.clone();
        assert!(error.payload().is_err());
        assert_eq!(
            error.payload().unwrap_err(),
            other_observer.payload().unwrap_err()
        );
    }

    #[test]
    fn unknown_custom_tool_error_preserves_name_and_owned_payload() {
        let payload = "raw".to_string().into_typed_schema_value().unwrap();
        let wire_payload = crate::encode_typed_schema_value(&payload).unwrap();
        let decoded: ToolError<CliError> = map_remote_tool_error(
            WitToolError::CustomError(CustomToolError {
                name: "new-error".to_string(),
                payload: wire_payload,
            }),
            &|_, _| Ok(None),
        );

        let ToolError::UnknownCustomError(error) = decoded else {
            panic!("unknown error was not preserved")
        };
        assert_eq!(error.name, "new-error");
        assert_eq!(
            String::from_value(error.payload().unwrap().value()).unwrap(),
            "raw".to_string()
        );
    }

    #[test]
    fn known_custom_tool_error_with_invalid_payload_is_protocol_error() {
        let payload = 42u32.into_typed_schema_value().unwrap();
        let wire_payload = crate::encode_typed_schema_value(&payload).unwrap();
        let decoded: ToolError<CliError> = map_remote_tool_error(
            WitToolError::CustomError(CustomToolError {
                name: "usage".to_string(),
                payload: wire_payload,
            }),
            &|name, value| {
                assert_eq!(name, "usage");
                String::from_value(value.value())
                    .map(CliError::Usage)
                    .map(Some)
                    .map_err(format_from_schema_error)
            },
        );
        assert!(matches!(decoded, ToolError::Rpc(RpcError::Protocol(_))));
    }

    #[test]
    async fn invocation_result_driver_shares_one_source_and_caches_its_outcome() {
        let starts = Rc::new(Cell::new(0));
        let polls = Rc::new(Cell::new(0));
        let driver = Rc::new(InvocationResultDriver::new({
            let starts = Rc::clone(&starts);
            let polls = Rc::clone(&polls);
            move || {
                starts.set(starts.get() + 1);
                Box::pin(poll_fn(move |cx| {
                    let poll_count = polls.get() + 1;
                    polls.set(poll_count);
                    if poll_count == 1 {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(Err(ToolError::Rpc(RpcError::Cancelled)))
                    }
                }))
            }
        }));

        let (first, second) = join(Rc::clone(&driver).wait(), Rc::clone(&driver).wait()).await;
        let cached = Rc::clone(&driver).wait().await;

        for outcome in [first, second, cached] {
            assert!(matches!(outcome, Err(ToolError::Rpc(RpcError::Cancelled))));
        }
        assert_eq!(starts.get(), 1, "the host get future is created once");
        assert_eq!(
            polls.get(),
            2,
            "cached observers do not poll the host future"
        );
    }

    #[test]
    async fn result_detach_releases_cached_ownership_but_not_delivered_values() {
        let capability = Rc::new(());
        let weak = Rc::downgrade(&capability);
        let disposed = Rc::new(Cell::new(0));
        let driver = Rc::new(
            crate::tool::invocation_result::InvocationResultDriver::with_disposal(
                move || Box::pin(async move { capability }),
                {
                    let disposed = Rc::clone(&disposed);
                    move || disposed.set(disposed.get() + 1)
                },
            ),
        );
        // Output-only progress must not claim or clone the cached capability.
        Rc::clone(&driver).drive().await;
        let delivered = Rc::clone(&driver).delivery().await.unwrap();
        assert_eq!(Rc::strong_count(&delivered), 2);
        assert!(driver.detach());
        assert!(!driver.detach());
        assert!(Rc::clone(&driver).delivery().await.is_none());
        assert_eq!(disposed.get(), 1);
        assert_eq!(Rc::strong_count(&delivered), 1);
        assert!(weak.upgrade().is_some());
        drop(delivered);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    async fn result_detach_discards_late_capability_and_keeps_progress_alive() {
        let capability = Rc::new(());
        let weak = Rc::downgrade(&capability);
        let ready = Rc::new(Cell::new(false));
        let disposed = Rc::new(Cell::new(false));
        let driver = Rc::new(
            crate::tool::invocation_result::InvocationResultDriver::with_disposal(
                {
                    let ready = Rc::clone(&ready);
                    move || {
                        let mut capability = Some(capability);
                        Box::pin(poll_fn(move |_| {
                            if ready.get() {
                                Poll::Ready(capability.take().unwrap())
                            } else {
                                Poll::Pending
                            }
                        }))
                    }
                },
                {
                    let disposed = Rc::clone(&disposed);
                    move || disposed.set(true)
                },
            ),
        );
        let mut delivery = Box::pin(Rc::clone(&driver).delivery());
        let mut progress = Box::pin(Rc::clone(&driver).drive());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(delivery.as_mut().poll(&mut cx).is_pending());
        assert!(progress.as_mut().poll(&mut cx).is_pending());
        driver.detach();
        assert!(matches!(delivery.as_mut().poll(&mut cx), Poll::Ready(None)));
        assert!(!disposed.get(), "an active get retains its host resource");
        assert!(weak.upgrade().is_some());
        ready.set(true);
        progress.await;
        assert!(disposed.get());
        assert!(weak.upgrade().is_none(), "late capabilities are not cached");
        assert!(Rc::clone(&driver).delivery().await.is_none());
        Rc::clone(&driver).drive().await;
    }

    #[test]
    async fn direct_result_detach_discards_unclaimed_wire_snapshot() {
        use crate::schema::wit::direct;
        let snapshot = Rc::new(direct::WireSnapshot::new(
            direct::encode(&83u32).unwrap().value_nodes,
        ));
        let weak = Rc::downgrade(&snapshot);
        let driver = Rc::new(crate::tool::invocation_result::InvocationResultDriver::new(
            move || {
                Box::pin(async move {
                    DirectInvocationResult {
                        snapshot,
                        root: Some(0),
                    }
                })
            },
        ));
        driver.detach();
        Rc::clone(&driver).drive().await;
        assert!(weak.upgrade().is_none());
        assert!(Rc::clone(&driver).delivery().await.is_none());
    }

    struct CountingWake(AtomicUsize);

    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn result_source_wakes_surviving_observer_when_latest_observer_is_dropped() {
        struct Source {
            ready: Cell<bool>,
            polls: Cell<usize>,
            waker: RefCell<Option<Waker>>,
        }

        let starts = Rc::new(Cell::new(0));
        let source = Rc::new(Source {
            ready: Cell::new(false),
            polls: Cell::new(0),
            waker: RefCell::new(None),
        });
        let driver = Rc::new(InvocationResultDriver::new({
            let starts = Rc::clone(&starts);
            let source = Rc::clone(&source);
            move || {
                starts.set(starts.get() + 1);
                Box::pin(poll_fn(move |cx| {
                    source.polls.set(source.polls.get() + 1);
                    if source.ready.get() {
                        Poll::Ready(Ok(InvocationResult { result: None }))
                    } else {
                        *source.waker.borrow_mut() = Some(cx.waker().clone());
                        Poll::Pending
                    }
                }))
            }
        }));

        let first_wake = Arc::new(CountingWake(AtomicUsize::new(0)));
        let second_wake = Arc::new(CountingWake(AtomicUsize::new(0)));
        let first_waker = Waker::from(Arc::clone(&first_wake));
        let second_waker = Waker::from(Arc::clone(&second_wake));
        let mut first_context = Context::from_waker(&first_waker);
        let mut second_context = Context::from_waker(&second_waker);
        let mut first = Box::pin(Rc::clone(&driver).wait());
        let mut second = Box::pin(Rc::clone(&driver).wait());

        assert!(first.as_mut().poll(&mut first_context).is_pending());
        assert!(second.as_mut().poll(&mut second_context).is_pending());
        drop(second);

        source.ready.set(true);
        source
            .waker
            .borrow_mut()
            .take()
            .expect("source registered the driver's stable waker")
            .wake();

        assert_eq!(first_wake.0.load(Ordering::SeqCst), 1);
        assert_eq!(second_wake.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            first.as_mut().poll(&mut first_context),
            Poll::Ready(Ok(InvocationResult { result: None }))
        ));
        assert_eq!(starts.get(), 1, "the host get future is created once");
        assert_eq!(source.polls.get(), 3);
    }

    struct FakeToolRpc;

    impl ToolRpcClient for FakeToolRpc {
        type Stdin = ();
        type Stdout = ();
        type Stderr = ();

        async fn invoke_and_await_tool(
            &self,
            _command_path: &[String],
            _input: crate::schema::wit::wire::TypedSchemaValue,
            _stdin: Option<Self::Stdin>,
            _stdout: Option<Self::Stdout>,
            _stderr: Option<Self::Stderr>,
        ) -> Result<host::InvocationResult, WitRpcError> {
            let payload = "bad flag".to_string().into_typed_schema_value().unwrap();
            let wire_payload = crate::encode_typed_schema_value(&payload).unwrap();

            Err(WitRpcError::RemoteToolError(WitToolError::CustomError(
                CustomToolError {
                    name: "usage".to_string(),
                    payload: wire_payload,
                },
            )))
        }
    }

    enum FakeFailure {
        Denied,
        RemoteInvalidInput,
    }

    struct FailingToolRpc(FakeFailure);

    impl ToolRpcClient for FailingToolRpc {
        type Stdin = ();
        type Stdout = ();
        type Stderr = ();

        async fn invoke_and_await_tool(
            &self,
            _command_path: &[String],
            _input: crate::schema::wit::wire::TypedSchemaValue,
            _stdin: Option<Self::Stdin>,
            _stdout: Option<Self::Stdout>,
            _stderr: Option<Self::Stderr>,
        ) -> Result<host::InvocationResult, WitRpcError> {
            Err(match self.0 {
                FakeFailure::Denied => WitRpcError::Denied("no access".to_string()),
                FakeFailure::RemoteInvalidInput => WitRpcError::RemoteToolError(
                    WitToolError::InvalidInput("bad wire input".to_string()),
                ),
            })
        }
    }

    #[test]
    async fn invoke_and_await_decoding_error_decodes_custom_tool_error_payload() {
        let input = ().into_typed_schema_value().unwrap();

        let decode_error = |name: String, value: TypedSchemaValue| {
            assert_eq!(name, "usage");
            String::from_value(value.value())
                .map(CliError::Usage)
                .map(Some)
                .map_err(format_from_schema_error)
        };

        match invoke_and_await(&FakeToolRpc, &[], &input, None, None, None, decode_error).await {
            Err(ToolError::Tool(CliError::Usage(message))) => assert_eq!(message, "bad flag"),
            Err(ToolError::Rpc(error)) => {
                panic!("expected declared tool error, got RPC error: {error:?}")
            }
            Err(ToolError::RemoteTool(error)) => {
                panic!("expected declared tool error, got remote tool error: {error:?}")
            }
            Err(ToolError::UnknownCustomError(error)) => {
                panic!("expected declared tool error, got unknown error: {error:?}")
            }
            Err(ToolError::MalformedRemoteOutput(message)) => {
                panic!("expected declared tool error, got malformed output: {message}")
            }
            Ok(_) => panic!("expected declared tool error, got success"),
        }
    }

    #[test]
    async fn invoke_and_await_distinguishes_rpc_and_remote_tool_errors() {
        let input = ().into_typed_schema_value().unwrap();

        match invoke_and_await_payload_error::<CliError, _>(
            &FailingToolRpc(FakeFailure::Denied),
            &[],
            &input,
            None,
            None,
            None,
        )
        .await
        {
            Err(ToolError::Rpc(RpcError::Denied(message))) => assert_eq!(message, "no access"),
            Err(other) => panic!("expected denied RPC error, got {other:?}"),
            Ok(_) => panic!("expected denied RPC error, got success"),
        }

        match invoke_and_await_payload_error::<CliError, _>(
            &FailingToolRpc(FakeFailure::RemoteInvalidInput),
            &[],
            &input,
            None,
            None,
            None,
        )
        .await
        {
            Err(ToolError::RemoteTool(RemoteToolError::InvalidInput(message))) => {
                assert_eq!(message, "bad wire input");
            }
            Err(other) => {
                panic!("expected structural remote tool error, got {other:?}")
            }
            Ok(_) => panic!("expected remote tool error, got success"),
        }
    }

    #[test]
    fn all_structural_remote_tool_errors_keep_their_variant() {
        let cases = [
            (
                WitToolError::InvalidToolName("bad name".to_string()),
                RemoteToolError::InvalidToolName("bad name".to_string()),
            ),
            (
                WitToolError::InvalidCommandPath(vec!["bad".to_string()]),
                RemoteToolError::InvalidCommandPath(vec!["bad".to_string()]),
            ),
            (
                WitToolError::InvalidInput("input".to_string()),
                RemoteToolError::InvalidInput("input".to_string()),
            ),
            (
                WitToolError::ConstraintViolation("constraint".to_string()),
                RemoteToolError::ConstraintViolation("constraint".to_string()),
            ),
            (
                WitToolError::InvalidResult("result".to_string()),
                RemoteToolError::InvalidResult("result".to_string()),
            ),
        ];
        for (wire, expected) in cases {
            let actual: ToolError<Infallible> =
                map_infallible_rpc_error(WitRpcError::RemoteToolError(wire));
            assert_eq!(actual, ToolError::RemoteTool(expected));
        }
    }

    #[test]
    async fn pending_result_observers_preserve_remote_tool_error() {
        let driver = Rc::new(InvocationResultDriver::new(|| {
            Box::pin(async {
                Err(map_rpc_error(
                    WitRpcError::RemoteToolError(WitToolError::ConstraintViolation(
                        "missing flag".to_string(),
                    )),
                    &|_, value| Ok(Some(value)),
                ))
            })
        }));
        let (first, second) = join(Rc::clone(&driver).wait(), Rc::clone(&driver).wait()).await;
        for outcome in [first, second] {
            assert!(matches!(
                outcome,
                Err(ToolError::RemoteTool(RemoteToolError::ConstraintViolation(message)))
                    if message == "missing flag"
            ));
        }
    }
}

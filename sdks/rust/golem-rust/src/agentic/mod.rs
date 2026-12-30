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

pub use crate::caller::{
    AccountAuthentication, AccountPrincipal, AgentPrincipal, Caller, CancelProbe, CancelSignal,
    Cancelled, CancelledResult, InvocationContext, IsCancelled, Principal, PrincipalKind,
    PrincipalRef, PrincipalRefParseError, TokenProvenance, ToolPrincipal, UserPrincipal,
};
pub type InputStream = wit_bindgen::StreamReader<
    Result<Vec<u8>, crate::golem_agentic::golem::tool::streams::ByteStreamFailure>,
>;
pub use crate::agent_config::*;
pub use agent::*;
#[doc(hidden)]
pub use agent_impl::install_agent_exports;
pub use agent_initiator::*;
pub use agent_registry::*;
pub use agent_stream::*;
pub use ambient_tool_rpc::*;
pub use errors::*;
#[doc(hidden)]
pub use exports::Component;
pub use extended_agent_type::*;
pub use extended_tool_type::*;
pub use golem_tool_metadata::{WireCanonicalInputModel, WireToolSchema, WireTypeRef};
pub use http::*;
#[doc(hidden)]
pub use identity::{
    __agent_id, __bind_self, __create_agent, __get_agent_by_id, __upsert_agent,
    __upsert_agent_or_panic,
};
pub use multimodal::*;
pub use resolved_agent::*;
pub use schema::*;
pub use snapshot_parts::{MultipartSnapshot, SnapshotPart};
pub use tool_client::*;
pub use tool_impl::OutputStream;
#[doc(hidden)]
pub use tool_impl::install_tool_exports;
pub use tool_literal::*;
pub use tool_refinement::*;
pub use tool_reflection::*;
pub use tool_registry::{
    ToolInvokeFuture, ToolInvokeFutureFor, ToolInvoker, get_all_tools, get_extended_tool_by_name,
    get_tool_by_name, get_tool_invoker_by_name, register_prepared_tool_invoker, register_tool,
    register_tool_invoker, register_wire_tool_invoker,
};
pub use unstructured_binary::*;
pub use unstructured_text::*;
pub use webhook::*;
pub use wit_bindgen::spawn_local;

pub use reflection::{
    DynamicFunctionClient, FunctionArgument, FunctionArgumentKind, FunctionClientCommandDefinition,
    FunctionClientDefinition, FunctionClientDefinitionBuilder, FunctionCommand, FunctionNode,
    FunctionReflectionError, FunctionType, ReflectedFunctionClient, ReflectedFunctionCustomError,
    TypedFunctionClient, TypedFunctionCommand, TypedUnitFunctionCommand, get_all_function_types,
    get_function_type,
};

pub use self::{
    AgentArgument as ActorArgument, AgentInitiator as ActorInitiator,
    AgentInitiators as ActorInitiators, AgentInstance as ActorInstance,
    AgentInvocationResult as ActorInvocationResult, AgentParameterProbe as ActorParameterProbe,
    AgentParameterSchema as ActorParameterSchema, AgentParameterStreams as ActorParameterStreams,
    AgentStream as ActorStream, AgentStreamWriter as ActorStreamWriter,
    AgentTypeName as ActorTypeName, AgentTypes as ActorTypes, AmbientToolRpc as AmbientFunctionRpc,
    BaseAgent as BaseActor, CollectedToolInvocation as CollectedFunctionInvocation,
    DirectAgentInput as DirectActorInput, DirectToolError as DirectFunctionError,
    DirectToolInput as DirectFunctionInput, EnrichedAgentMethod as EnrichedActorMethod,
    ExclusiveAgent as ExclusiveActor,
    ExtendedAgentConfigDeclaration as ExtendedActorConfigDeclaration,
    ExtendedAgentConstructor as ExtendedActorConstructor, ExtendedAgentType as ExtendedActorType,
    ReadAgentParameter as ReadActorParameter, RemoteToolError as RemoteFunctionError,
    ResolvedAgent as ResolvedActor, StartedToolRpcClient as StartedFunctionRpcClient,
    Tool as Function, ToolError as FunctionError, ToolInvocation as FunctionInvocation,
    ToolInvocationOutput as FunctionInvocationOutput, ToolInvokeFuture as FunctionInvokeFuture,
    ToolInvokeFutureFor as FunctionInvokeFutureFor, ToolInvoker as FunctionInvoker,
    ToolLeafCommand as FunctionLeafCommand, ToolRpcClient as FunctionRpcClient,
    ToolSubtreeCommand as FunctionSubtreeCommand, WireToolDescriptorFn as WireFunctionDescriptorFn,
    WireToolSchema as WireFunctionSchema, WriteAgentParameter as WriteActorParameter,
    ambient_tool_rpc as ambient_function_rpc, custom_tool_error as custom_function_error,
    decode_declared_tool_error as decode_declared_function_error,
    encode_direct_tool_input as encode_direct_function_input,
    encode_direct_tool_input_with_descriptor as encode_direct_function_input_with_descriptor,
    encode_direct_tool_value as encode_direct_function_value, get_agent_id as get_actor_id,
    get_agent_type_by_name as get_actor_type_by_name, get_all_agent_types as get_all_actor_types,
    get_all_tools as get_all_functions,
    get_enriched_agent_type_by_name as get_enriched_actor_type_by_name,
    get_extended_tool_by_name as get_extended_function_by_name,
    get_resolved_agent as get_resolved_actor, get_tool_by_name as get_function_by_name,
    get_tool_invoker_by_name as get_function_invoker_by_name,
    has_registered_agent_type as has_registered_actor_type,
    install_agent_exports as install_actor_exports,
    install_tool_exports as install_function_exports, invalid_tool_name as invalid_function_name,
    pump_tool_stdin as pump_function_stdin, register_agent_initiator as register_actor_initiator,
    register_agent_type as register_actor_type,
    register_initialized_agent as register_initialized_actor,
    register_prepared_tool_invoker as register_prepared_function_invoker,
    register_tool as register_function, register_tool_invoker as register_function_invoker,
    register_wire_agent_type as register_wire_actor_type,
    register_wire_tool_invoker as register_wire_function_invoker,
    start_tool_invocation as start_function_invocation,
    start_tool_invocation_direct_input as start_function_invocation_direct_input,
    tool_protocol_error as function_protocol_error, tool_value_schema as function_value_schema,
    with_agent_initiator as with_actor_initiator, with_agent_instance as with_actor_instance,
    with_agent_instance_async as with_actor_instance_async,
};

mod agent;
#[cfg(feature = "export_golem_agentic")]
mod agent_impl;
mod agent_initiator;
mod agent_registry;
mod agent_stream;
pub mod ambient_tool_rpc;
mod errors;
pub(crate) mod exports;
mod extended_agent_type;
mod extended_tool_type;
mod http;
mod identity;
mod multimodal;
mod principal_serde;
pub mod reflection;
mod resolved_agent;
mod schema;
pub mod snapshot_auto;
mod snapshot_parts;
mod tool_client;
mod tool_impl;
mod tool_literal;
mod tool_refinement;
mod tool_reflection;
mod tool_registry;
mod unstructured_binary;
mod unstructured_text;
mod webhook;

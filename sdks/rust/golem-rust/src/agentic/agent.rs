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

use crate::caller::{InvocationContext, LiveValue, Rule8};
use crate::golem_agentic::exports::golem::agent::guest::AgentType;
use crate::schema::wit::wire::AgentError;
use crate::schema::wit::{direct, wire};

pub struct AgentInvocationResult {
    pub value: Option<wire::SchemaValueTree>,
}

#[doc(hidden)]
pub struct DirectAgentInput {
    reader: direct::WireReader,
    fields: std::vec::IntoIter<wire::ValueNodeIndex>,
}

impl DirectAgentInput {
    pub fn new(input: wire::SchemaValueTree) -> Result<Self, direct::WireError> {
        let mut reader = direct::WireReader::new(input.value_nodes);
        let wire::SchemaValueNode::RecordValue(fields) = reader.take(input.root)? else {
            return Err(direct::WireError::Shape("agent input record"));
        };
        Ok(Self {
            reader,
            fields: fields.into_iter(),
        })
    }

    pub fn take<T: direct::FromWire>(&mut self) -> Result<T, direct::WireError> {
        let index = self
            .fields
            .next()
            .ok_or(direct::WireError::Shape("agent argument"))?;
        T::read_wire(&mut self.reader, index)
    }

    pub fn finish(self) -> Result<(), direct::WireError> {
        if self.fields.len() != 0 {
            return Err(direct::WireError::Shape("extra agent arguments"));
        }
        self.reader.finish()
    }
}

#[doc(hidden)]
pub struct AgentParameterProbe<T>(pub std::marker::PhantomData<T>);

#[doc(hidden)]
pub trait AgentParameterSchema {
    /// The input field of a user-supplied parameter, or `None` for a parameter that the SDK
    /// injects and callers never supply.
    fn parameter_schema(
        self,
        name: &str,
        builder: &mut direct::WireSchemaBuilder,
    ) -> Option<crate::golem_agentic::golem::agent::common::NamedField>;
}

impl<T: direct::WireSchema> AgentParameterSchema for &&AgentParameterProbe<T> {
    fn parameter_schema(
        self,
        name: &str,
        builder: &mut direct::WireSchemaBuilder,
    ) -> Option<crate::golem_agentic::golem::agent::common::NamedField> {
        Some(crate::golem_agentic::golem::agent::common::NamedField {
            name: name.to_string(),
            source: crate::golem_agentic::golem::agent::common::FieldSource::UserSupplied,
            schema: T::append_schema(builder),
            metadata: direct::empty_metadata(),
        })
    }
}

impl AgentParameterSchema for &AgentParameterProbe<InvocationContext> {
    fn parameter_schema(
        self,
        _name: &str,
        _builder: &mut direct::WireSchemaBuilder,
    ) -> Option<crate::golem_agentic::golem::agent::common::NamedField> {
        None
    }
}

impl<T: LiveValue> AgentParameterSchema for &AgentParameterProbe<T> {
    fn parameter_schema(
        self,
        _name: &str,
        _builder: &mut direct::WireSchemaBuilder,
    ) -> Option<crate::golem_agentic::golem::agent::common::NamedField> {
        let () = Rule8::<T>::REJECTED;
        None
    }
}

#[doc(hidden)]
pub trait AgentParameterStreams {
    fn parameter_contains_stream(self) -> bool;
}

impl<T: direct::WireSchema> AgentParameterStreams for &&AgentParameterProbe<T> {
    fn parameter_contains_stream(self) -> bool {
        T::contains_stream(&mut std::collections::HashSet::new())
    }
}

impl AgentParameterStreams for &AgentParameterProbe<InvocationContext> {
    fn parameter_contains_stream(self) -> bool {
        false
    }
}

impl<T: LiveValue> AgentParameterStreams for &AgentParameterProbe<T> {
    fn parameter_contains_stream(self) -> bool {
        let () = Rule8::<T>::REJECTED;
        false
    }
}

#[doc(hidden)]
pub trait ReadAgentParameter {
    type Value;
    fn read_parameter(
        self,
        input: &mut DirectAgentInput,
        context: &InvocationContext,
    ) -> Result<Self::Value, direct::WireError>;
}

impl<T: direct::FromWire> ReadAgentParameter for &&AgentParameterProbe<T> {
    type Value = T;

    fn read_parameter(
        self,
        input: &mut DirectAgentInput,
        _: &InvocationContext,
    ) -> Result<T, direct::WireError> {
        input.take()
    }
}

impl ReadAgentParameter for &AgentParameterProbe<InvocationContext> {
    type Value = InvocationContext;

    fn read_parameter(
        self,
        _: &mut DirectAgentInput,
        context: &InvocationContext,
    ) -> Result<InvocationContext, direct::WireError> {
        Ok(context.clone())
    }
}

impl<T: LiveValue> ReadAgentParameter for &AgentParameterProbe<T> {
    type Value = T;

    fn read_parameter(
        self,
        _: &mut DirectAgentInput,
        _: &InvocationContext,
    ) -> Result<T, direct::WireError> {
        let () = Rule8::<T>::REJECTED;
        Err(direct::WireError::Shape("live value"))
    }
}

#[doc(hidden)]
pub struct AgentArgument<'a, T>(pub &'a T);

#[doc(hidden)]
#[allow(async_fn_in_trait)]
pub trait WriteAgentParameter {
    fn preflight_parameter(
        self,
        resources: &mut direct::WirePreflight,
    ) -> Result<(), direct::WireError>;
    async fn prepare_parameter(self) -> Result<(), direct::WireError>;
    fn write_parameter(
        self,
        writer: &mut direct::WireWriter,
    ) -> Result<Option<wire::ValueNodeIndex>, direct::WireError>;
}

impl<T: direct::IntoWire> WriteAgentParameter for &&AgentArgument<'_, T> {
    fn preflight_parameter(
        self,
        resources: &mut direct::WirePreflight,
    ) -> Result<(), direct::WireError> {
        self.0.preflight(resources)
    }
    async fn prepare_parameter(self) -> Result<(), direct::WireError> {
        self.0.prepare_wire().await
    }
    fn write_parameter(
        self,
        writer: &mut direct::WireWriter,
    ) -> Result<Option<wire::ValueNodeIndex>, direct::WireError> {
        self.0.write_wire(writer).map(Some)
    }
}

impl WriteAgentParameter for &AgentArgument<'_, InvocationContext> {
    fn preflight_parameter(self, _: &mut direct::WirePreflight) -> Result<(), direct::WireError> {
        Ok(())
    }
    async fn prepare_parameter(self) -> Result<(), direct::WireError> {
        Ok(())
    }
    fn write_parameter(
        self,
        _: &mut direct::WireWriter,
    ) -> Result<Option<wire::ValueNodeIndex>, direct::WireError> {
        Ok(None)
    }
}

impl<T: LiveValue> WriteAgentParameter for &AgentArgument<'_, T> {
    fn preflight_parameter(self, _: &mut direct::WirePreflight) -> Result<(), direct::WireError> {
        let () = Rule8::<T>::REJECTED;
        Ok(())
    }
    async fn prepare_parameter(self) -> Result<(), direct::WireError> {
        let () = Rule8::<T>::REJECTED;
        Ok(())
    }
    fn write_parameter(
        self,
        _: &mut direct::WireWriter,
    ) -> Result<Option<wire::ValueNodeIndex>, direct::WireError> {
        let () = Rule8::<T>::REJECTED;
        Ok(None)
    }
}

#[derive(Debug)]
pub enum SnapshotData {
    Json(Vec<u8>),
    Bytes(Vec<u8>),
    Multipart {
        state: Vec<u8>,
        parts: std::collections::BTreeMap<String, super::SnapshotPart>,
    },
}

#[derive(Debug)]
pub struct SnapshotRestoreContext {
    pub agent_type: String,
    /// The agent's constructor parameters, in the form `initialize` received them when the
    /// agent was created.
    pub parameters: wire::SchemaValueTree,
    pub agent_id: crate::AgentId,
}

/// An agent whose methods share the agent value. Invocations of a non-serial agent can overlap,
/// so `invoke` takes `&self`; state that methods change lives in `Cell`, `RefCell` or an async
/// mutex.
#[async_trait::async_trait(?Send)]
pub trait BaseAgent {
    /// Gets the ID of this agent.
    fn get_agent_id(&self) -> crate::AgentId;

    /// Actor spelling of [`BaseAgent::get_agent_id`].
    ///
    /// If an agent trait also declares `get_actor_id`, method syntax can be ambiguous when both
    /// traits are in scope. Use `BaseAgent::get_actor_id(self)` for this identity accessor, or
    /// qualify the call with the agent trait for the user-defined method.
    fn get_actor_id(&self) -> crate::AgentId {
        self.get_agent_id()
    }

    /// Dynamically performs a method invocation on this agent
    async fn invoke(
        &self,
        method_name: String,
        input: wire::SchemaValueTree,
        context: InvocationContext,
    ) -> Result<AgentInvocationResult, AgentError>;

    /// Gets the agent type metadata of this agent
    fn get_definition(&self) -> AgentType;

    async fn save_snapshot_base(&self) -> Result<SnapshotData, String>;
}

/// An agent with methods that take `&mut self`. Only a serial agent can have them, because a
/// method holds the agent value exclusively until it returns. [`ResolvedAgent::exclusive`]
/// adapts it to a [`BaseAgent`].
///
/// [`ResolvedAgent::exclusive`]: crate::agentic::ResolvedAgent::exclusive
#[async_trait::async_trait(?Send)]
pub trait ExclusiveAgent {
    /// Gets the ID of this agent.
    fn get_agent_id(&self) -> crate::AgentId;

    /// Actor spelling of [`ExclusiveAgent::get_agent_id`].
    ///
    /// If an agent trait also declares `get_actor_id`, method syntax can be ambiguous when both
    /// traits are in scope. Use `ExclusiveAgent::get_actor_id(self)` for this identity accessor, or
    /// qualify the call with the agent trait for the user-defined method.
    fn get_actor_id(&self) -> crate::AgentId {
        self.get_agent_id()
    }

    /// Dynamically performs a method invocation on this agent
    async fn invoke(
        &mut self,
        method_name: String,
        input: wire::SchemaValueTree,
        context: InvocationContext,
    ) -> Result<AgentInvocationResult, AgentError>;

    /// Gets the agent type metadata of this agent
    fn get_definition(&self) -> AgentType;

    async fn save_snapshot_base(&self) -> Result<SnapshotData, String>;
}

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

use serde::Deserialize;

use super::{
    SerializableDiscoveredTools, SerializableToolPositionalRequest, SerializableToolResultValue,
};
use crate::schema::conversion::{FromSchemaError, IntoSchema, SchemaBuilder, value_kind};
use crate::schema::metadata::TypeId;
use crate::schema::schema_type::SchemaType;
use crate::schema::schema_value::SchemaValue;
use crate::schema::tool::DiscoveredTool;
use crate::schema::{SchemaGraph, TypedSchemaValue};

impl IntoSchema for super::PublicRpcResponse {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.model.oplog.payload.HostResponseGolemRpcInvokeAndAwait")
    }

    fn register_in(builder: &mut SchemaBuilder) -> SchemaType {
        let id = Self::type_id();
        if !builder.is_registered(&id) {
            builder.reserve(id.clone());
            let body = SchemaType::record_from_fields([(
                "result",
                <Result<SchemaValue, super::SerializableRpcError>>::register_in(builder),
            )]);
            builder.commit(
                id.clone(),
                Some("HostResponseGolemRpcInvokeAndAwait".into()),
                Default::default(),
                body,
            );
        }
        SchemaType::ref_to(id)
    }

    fn to_value(&self) -> SchemaValue {
        SchemaValue::Record {
            fields: vec![self.result.to_value()],
        }
    }
}

impl IntoSchema for super::PublicInvocationAwait {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.model.oplog.payload.HostResponseGolemRpcInvocationAwait")
    }

    fn register_in(builder: &mut SchemaBuilder) -> SchemaType {
        let id = Self::type_id();
        if !builder.is_registered(&id) {
            builder.reserve(id.clone());
            let body =
                SchemaType::record_from_fields(
                    [
                        (
                            "result",
                            <Result<
                                super::SerializableInvocationOutput,
                                super::SerializableRpcError,
                            >>::register_in(builder),
                        ),
                    ],
                );
            builder.commit(
                id.clone(),
                Some("HostResponseGolemRpcInvocationAwait".into()),
                Default::default(),
                body,
            );
        }
        SchemaType::ref_to(id)
    }

    fn to_value(&self) -> SchemaValue {
        SchemaValue::Record {
            fields: vec![self.result.to_value()],
        }
    }
}

impl super::RecordedInvocationOutput {
    /// The recorded form of `output` and the schema of its tool value.
    pub fn from_output(output: super::SerializableInvocationOutput) -> (Self, Option<SchemaGraph>) {
        match output {
            super::SerializableInvocationOutput::Agent(value) => (Self::Agent(value), None),
            super::SerializableInvocationOutput::Tool(result) => match result.result {
                Some(value) => {
                    let (schema, value) = value.into_parts();
                    (Self::Tool(Some(value)), Some(schema))
                }
                None => (Self::Tool(None), None),
            },
        }
    }

    /// Whether the output is a tool value whose schema the record leaves out.
    pub fn has_declared_schema(&self) -> bool {
        matches!(self, Self::Tool(Some(_)))
    }

    /// The typed output, with `declared` as the schema of a tool value.
    pub fn into_output(
        self,
        declared: Option<SchemaGraph>,
    ) -> Result<super::SerializableInvocationOutput, String> {
        Ok(match self {
            Self::Agent(value) => super::SerializableInvocationOutput::Agent(value),
            Self::Tool(value) => {
                super::SerializableInvocationOutput::Tool(super::SerializableToolInvocationResult {
                    result: match value {
                        Some(value) => Some(Box::new(TypedSchemaValue::new(
                            declared.ok_or("recorded tool result has no declared schema")?,
                            value,
                        ))),
                        None => None,
                    },
                })
            }
        })
    }
}

impl IntoSchema for super::PublicToolOperationTerminal {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.model.oplog.payload.types.SerializableToolOperationTerminal")
    }

    fn register_in(builder: &mut SchemaBuilder) -> SchemaType {
        let id = Self::type_id();
        if !builder.is_registered(&id) {
            builder.reserve(id.clone());
            let body = SchemaType::record_from_fields([
                (
                    "body_execution",
                    super::SerializableEntityBodyExecution::register_in(builder),
                ),
                (
                    "result",
                    <Result<
                        super::SerializableToolStructuredResult,
                        super::SerializableToolRpcError,
                    >>::register_in(builder),
                ),
                (
                    "admission_refusal",
                    <Option<super::SerializableToolAdmissionRefusal>>::register_in(builder),
                ),
            ]);
            builder.commit(
                id.clone(),
                Some("SerializableToolOperationTerminal".into()),
                Default::default(),
                body,
            );
        }
        SchemaType::ref_to(id)
    }

    fn to_value(&self) -> SchemaValue {
        SchemaValue::Record {
            fields: vec![
                self.body_execution.to_value(),
                self.result.to_value(),
                self.admission_refusal.to_value(),
            ],
        }
    }
}

impl From<Result<SchemaValue, super::SerializableRpcError>> for super::RecordedRpcResult {
    fn from(value: Result<SchemaValue, super::SerializableRpcError>) -> Self {
        Self::Inline(value)
    }
}

impl super::RecordedRpcResult {
    pub fn into_inline(self) -> Result<Result<SchemaValue, super::SerializableRpcError>, String> {
        match self {
            Self::Inline(value) => Ok(value),
            Self::Remote(_) => Err("scalar RPC response refers to a stream journal".to_string()),
        }
    }
}

impl super::SerializableToolOperationTerminal {
    /// The terminal of a call that failed with `error`, without an admission refusal.
    pub fn failed(
        body_execution: super::SerializableEntityBodyExecution,
        error: super::SerializableToolRpcError,
    ) -> Self {
        Self {
            body_execution,
            result: super::RecordedToolResult::Failure(error),
            admission_refusal: None,
        }
    }
}

impl super::RecordedToolResult {
    /// The recorded form of a result without streams, whose success has the declared schema.
    pub fn inline(
        result: Result<super::SerializableToolStructuredResult, super::SerializableToolRpcError>,
    ) -> Self {
        match result {
            Ok(result) => Self::Success(result.result.map(|value| value.value.into_parts().1)),
            Err(error) => Self::Failure(error),
        }
    }

    /// Whether the result is a value whose schema the record leaves out.
    pub fn has_declared_schema(&self) -> bool {
        matches!(self, Self::Success(Some(_)) | Self::RemoteSuccess(_))
    }

    /// The typed result, with `declared` as the schema of a success. A result that holds a stream
    /// needs its stream session instead.
    pub fn into_inline(
        self,
        declared: Option<&SchemaGraph>,
    ) -> Result<
        Result<super::SerializableToolStructuredResult, super::SerializableToolRpcError>,
        String,
    > {
        match self {
            Self::Success(None) => Ok(Ok(super::SerializableToolStructuredResult { result: None })),
            Self::Success(Some(value)) => {
                let schema = declared.ok_or("recorded tool result has no declared schema")?;
                Ok(Ok(super::SerializableToolStructuredResult {
                    result: Some(SerializableToolResultValue {
                        value: TypedSchemaValue::new(schema.clone(), value),
                    }),
                }))
            }
            Self::Failure(error) => Ok(Err(error)),
            Self::RemoteSuccess(_) | Self::RemoteCustomError { .. } => {
                Err("tool result reference requires its stream session".to_string())
            }
        }
    }
}

impl crate::schema::conversion::IntoSchema for SerializableDiscoveredTools {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.model.oplog.payload.SerializableDiscoveredTools")
    }

    fn register_in(_builder: &mut SchemaBuilder) -> SchemaType {
        SchemaType::string()
    }

    fn to_value(&self) -> SchemaValue {
        stacker::maybe_grow(2 << 20, 64 << 20, || {
            SchemaValue::String(
                serde_json::to_string(&self.0).expect("discovered tools are JSON-serializable"),
            )
        })
    }
}

impl crate::schema::conversion::FromSchema for SerializableDiscoveredTools {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        match value {
            SchemaValue::String(json) => stacker::maybe_grow(2 << 20, 64 << 20, || {
                // These are already validated internal definitions, not upstream MCP input.
                let mut decoder = serde_json::Deserializer::from_str(json);
                decoder.disable_recursion_limit();
                let tools = <Vec<DiscoveredTool> as Deserialize>::deserialize(&mut decoder)
                    .map_err(|error| FromSchemaError::custom(error.to_string()))?;
                decoder
                    .end()
                    .map_err(|error| FromSchemaError::custom(error.to_string()))?;
                Ok(Self(tools))
            }),
            other => Err(FromSchemaError::shape_mismatch(
                "string",
                value_kind(other),
                "SerializableDiscoveredTools",
            )),
        }
    }
}

impl SerializableToolResultValue {
    pub fn from_typed(value: &TypedSchemaValue) -> Result<Self, String> {
        Ok(Self {
            value: value.clone(),
        })
    }

    pub fn into_typed(self) -> Result<TypedSchemaValue, String> {
        Ok(self.value)
    }
}

impl SerializableToolPositionalRequest {
    pub fn expected_description(self) -> &'static str {
        match self {
            Self::SetRetryPolicy => "SetRetryPolicy",
            Self::RemoveRetryPolicy => "RemoveRetryPolicy",
        }
    }
}

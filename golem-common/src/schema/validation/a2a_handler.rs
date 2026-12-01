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

//! The A2A handler contract of an agent type.
//!
//! An agent type that declares `a2a` names one method as its handler. The
//! handler takes exactly one standard multimodal value and returns nothing, a
//! multimodal value, a stream of multimodal values, or one stream of task
//! updates. Each output may be the `Ok` case of a `result<X, E>`; the `Err`
//! case is the handler's declared error, and the case of the variant or enum
//! `E` named `rejected` is the declared `rejected` outcome.

use crate::schema::agent::{AgentMethodSchema, AgentTypeSchema, OutputSchema};
use crate::schema::graph::SchemaGraph;
use crate::schema::multimodal::{
    is_standard_multimodal_schema_type, is_task_update_schema_type, multimodal_variant_cases,
};
use crate::schema::schema_type::SchemaType;
use std::fmt::{self, Display, Formatter};

/// The case name of a handler's declared error that A2A reports as `REJECTED`.
pub const REJECTED_CASE_NAME: &str = "rejected";

/// What an A2A handler returns, without its optional `result` wrapper.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum A2aHandlerOutput {
    Unit,
    Multimodal,
    MultimodalStream,
    TaskUpdateStream,
}

/// A validated A2A handler.
#[derive(Clone, Debug, PartialEq)]
pub struct A2aHandler<'a> {
    pub method: &'a AgentMethodSchema,
    pub output: A2aHandlerOutput,
    /// Whether the output is `result<X, E>`, so that `E` is a declared error.
    pub has_declared_error: bool,
    /// The index of the declared `rejected` case in the variant or enum `E`,
    /// when `E` has one.
    pub rejected_case: Option<u32>,
}

/// Why an agent type's A2A handler is not valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum A2aHandlerError {
    /// `handler` names the constructor instead of a method.
    HandlerIsConstructor,
    /// No method has the name in `handler`.
    MissingMethod,
    /// The handler does not take exactly one parameter.
    WrongParameterCount { count: usize },
    /// The handler's parameter is a custom or advanced multimodal value.
    InputIsCustomMultimodal { parameter: String },
    /// The handler's parameter is not a multimodal value.
    InputIsNotStandardMultimodal { parameter: String },
    /// The handler returns a type that an A2A handler may not return.
    OutputNotAllowed {
        found: &'static str,
        in_result: bool,
    },
    /// The handler returns a stream of a type other than multimodal values or
    /// task updates.
    StreamItemNotAllowed {
        found: &'static str,
        in_result: bool,
    },
    /// The handler returns more than one stream.
    SeveralStreams { count: usize, in_result: bool },
    /// The handler's declared error contains a stream.
    StreamInError,
}

impl Display for A2aHandlerError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let place = |in_result: bool| {
            if in_result {
                "the Ok case of its result"
            } else {
                "its output"
            }
        };
        match self {
            A2aHandlerError::HandlerIsConstructor => {
                write!(f, "it names the constructor; the handler must be a method")
            }
            A2aHandlerError::MissingMethod => write!(f, "the agent type has no such method"),
            A2aHandlerError::WrongParameterCount { count } => write!(
                f,
                "it takes {count} parameters; an A2A handler takes exactly one standard multimodal parameter"
            ),
            A2aHandlerError::InputIsCustomMultimodal { parameter } => write!(
                f,
                "its parameter `{parameter}` is a custom or advanced multimodal; an A2A handler takes the standard multimodal"
            ),
            A2aHandlerError::InputIsNotStandardMultimodal { parameter } => write!(
                f,
                "its parameter `{parameter}` is not a standard multimodal value"
            ),
            A2aHandlerError::OutputNotAllowed { found, in_result } => write!(
                f,
                "{} is {found}; an A2A handler returns nothing, a multimodal value, a stream of multimodal values or a stream of task updates",
                place(*in_result)
            ),
            A2aHandlerError::StreamItemNotAllowed { found, in_result } => write!(
                f,
                "{} is a stream of {found}; an A2A handler streams only multimodal values or task updates",
                place(*in_result)
            ),
            A2aHandlerError::SeveralStreams { count, in_result } => write!(
                f,
                "{} has {count} streams; an A2A handler returns at most one stream",
                place(*in_result)
            ),
            A2aHandlerError::StreamInError => write!(
                f,
                "the Err case of its result contains a stream; an A2A handler streams only in its output"
            ),
        }
    }
}

/// Check the A2A handler that `agent_type` declares. Returns `Ok(None)` when
/// the agent type declares no `a2a`.
pub fn validate_a2a_handler(
    agent_type: &AgentTypeSchema,
) -> Result<Option<A2aHandler<'_>>, A2aHandlerError> {
    let Some(a2a) = &agent_type.a2a else {
        return Ok(None);
    };
    let Some(method) = agent_type.methods.iter().find(|m| m.name == a2a.handler) else {
        return Err(
            if agent_type.constructor.name.as_deref() == Some(a2a.handler.as_str()) {
                A2aHandlerError::HandlerIsConstructor
            } else {
                A2aHandlerError::MissingMethod
            },
        );
    };
    let graph = &agent_type.schema;

    let fields = method.input_schema.fields();
    let [parameter] = fields else {
        return Err(A2aHandlerError::WrongParameterCount {
            count: fields.len(),
        });
    };
    if !is_standard_multimodal_schema_type(graph, &parameter.schema).unwrap_or(false) {
        return Err(
            if multimodal_variant_cases(graph, &parameter.schema)
                .ok()
                .flatten()
                .is_some()
            {
                A2aHandlerError::InputIsCustomMultimodal {
                    parameter: parameter.name.clone(),
                }
            } else {
                A2aHandlerError::InputIsNotStandardMultimodal {
                    parameter: parameter.name.clone(),
                }
            },
        );
    }

    let (output, has_declared_error, rejected_case) = match &method.output_schema {
        OutputSchema::Unit => (A2aHandlerOutput::Unit, false, None),
        OutputSchema::Single(ty) => match resolve(graph, ty) {
            SchemaType::Result { spec, .. } => {
                let output = match &spec.ok {
                    None => A2aHandlerOutput::Unit,
                    Some(ok) => classify_output(graph, ok, true)?,
                };
                if let Some(err) = spec.err.as_deref()
                    && count_streams(graph, err, &mut Vec::new()) > 0
                {
                    return Err(A2aHandlerError::StreamInError);
                }
                let rejected_case = spec
                    .err
                    .as_deref()
                    .and_then(|err| rejected_case_of(graph, err));
                (output, true, rejected_case)
            }
            _ => (classify_output(graph, ty, false)?, false, None),
        },
    };

    Ok(Some(A2aHandler {
        method,
        output,
        has_declared_error,
        rejected_case,
    }))
}

/// The index of the case named `rejected` in a declared error type `err`, when
/// `err` is a variant or an enum. Any other type has no `rejected` case.
pub fn rejected_case_of(graph: &SchemaGraph, err: &SchemaType) -> Option<u32> {
    let index = match resolve(graph, err) {
        SchemaType::Variant { cases, .. } => cases
            .iter()
            .position(|case| case.name == REJECTED_CASE_NAME),
        SchemaType::Enum { cases, .. } => cases.iter().position(|case| case == REJECTED_CASE_NAME),
        _ => None,
    };
    index.map(|index| index as u32)
}

fn resolve<'a>(graph: &'a SchemaGraph, ty: &'a SchemaType) -> &'a SchemaType {
    graph.resolve_ref(ty).unwrap_or(ty)
}

fn is_multimodal(graph: &SchemaGraph, ty: &SchemaType) -> bool {
    multimodal_variant_cases(graph, ty).ok().flatten().is_some()
}

fn classify_output(
    graph: &SchemaGraph,
    ty: &SchemaType,
    in_result: bool,
) -> Result<A2aHandlerOutput, A2aHandlerError> {
    if is_multimodal(graph, ty) {
        return Ok(A2aHandlerOutput::Multimodal);
    }
    match resolve(graph, ty) {
        SchemaType::Stream {
            inner: Some(item), ..
        } => {
            if is_multimodal(graph, item) {
                Ok(A2aHandlerOutput::MultimodalStream)
            } else if is_task_update_schema_type(graph, item).unwrap_or(false) {
                Ok(A2aHandlerOutput::TaskUpdateStream)
            } else {
                Err(A2aHandlerError::StreamItemNotAllowed {
                    found: kind_name(resolve(graph, item)),
                    in_result,
                })
            }
        }
        SchemaType::Stream { inner: None, .. } => Err(A2aHandlerError::StreamItemNotAllowed {
            found: "no values",
            in_result,
        }),
        other => {
            let count = count_streams(graph, other, &mut Vec::new());
            if count > 1 {
                Err(A2aHandlerError::SeveralStreams { count, in_result })
            } else {
                Err(A2aHandlerError::OutputNotAllowed {
                    found: kind_name(other),
                    in_result,
                })
            }
        }
    }
}

fn count_streams<'a>(
    graph: &'a SchemaGraph,
    ty: &'a SchemaType,
    visiting: &mut Vec<&'a SchemaType>,
) -> usize {
    let ty = resolve(graph, ty);
    if visiting.iter().any(|seen| std::ptr::eq(*seen, ty)) {
        return 0;
    }
    visiting.push(ty);
    let count = match ty {
        SchemaType::Stream { .. } => 1,
        SchemaType::Record { fields, .. } => fields
            .iter()
            .map(|field| count_streams(graph, &field.body, visiting))
            .sum(),
        SchemaType::Variant { cases, .. } => cases
            .iter()
            .filter_map(|case| case.payload.as_ref())
            .map(|payload| count_streams(graph, payload, visiting))
            .sum(),
        SchemaType::Tuple { elements, .. } => elements
            .iter()
            .map(|element| count_streams(graph, element, visiting))
            .sum(),
        SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
            count_streams(graph, element, visiting)
        }
        SchemaType::Map { key, value, .. } => {
            count_streams(graph, key, visiting) + count_streams(graph, value, visiting)
        }
        SchemaType::Union { spec, .. } => spec
            .branches
            .iter()
            .map(|branch| count_streams(graph, &branch.body, visiting))
            .sum(),
        SchemaType::Secret { spec, .. } => count_streams(graph, &spec.inner, visiting),
        SchemaType::Option { inner, .. } => count_streams(graph, inner, visiting),
        SchemaType::Result { spec, .. } => spec
            .ok
            .iter()
            .chain(spec.err.iter())
            .map(|t| count_streams(graph, t, visiting))
            .sum(),
        _ => 0,
    };
    visiting.pop();
    count
}

fn kind_name(ty: &SchemaType) -> &'static str {
    match ty {
        SchemaType::Record { .. } => "a record",
        SchemaType::Variant { .. } => "a variant",
        SchemaType::Enum { .. } => "an enum",
        SchemaType::Tuple { .. } => "a tuple",
        SchemaType::List { .. } | SchemaType::FixedList { .. } => "a list",
        SchemaType::Option { .. } => "an option",
        SchemaType::Result { .. } => "a nested result",
        SchemaType::Map { .. } => "a map",
        SchemaType::Stream { .. } => "a stream",
        SchemaType::String { .. } | SchemaType::Char { .. } => "a string",
        SchemaType::Text { .. } => "text",
        SchemaType::Binary { .. } => "binary",
        SchemaType::Json { .. } => "json",
        _ => "a scalar",
    }
}

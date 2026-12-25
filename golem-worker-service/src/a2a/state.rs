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

//! The A2A task state of an invocation of the handler (4.3 Rule 12).
//!
//! The invocation's outcome decides first: a finished invocation always has its terminal state.
//! A declared error is the `Err` case of the handler's `result<X, E>` output. Its case named
//! `rejected` makes the task REJECTED, with the case's payload as the status message, and no
//! message when the case has no payload, as for the `rejected` case of an enum. Any other case
//! makes the task FAILED. A multimodal payload gives its own parts as the status message; any
//! other payload, or none, gives one `data` part `{ "<case-name>": ... }` that names the case. A
//! result that the agent returned before it failed in its background work decides the task as
//! a returned result does.
//!
//! An outcome that a finished method invocation cannot have, such as a missing result, is an
//! error and never a task state.

use super::projection::{case_only_part, message_parts};
use crate::api::invocation::{InvocationBackgroundFailure, InvocationOutcome, InvocationState};
use golem_a2a::a2a::TaskState;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::multimodal::{PartAnnotations, StandardPart};
use golem_common::schema::schema_type::SchemaType;
use golem_common::schema::schema_value::{ResultValuePayload, SchemaValue, VariantValuePayload};

/// What an invocation of the handler is as an A2A task.
#[derive(Debug)]
pub struct TaskView<'a> {
    pub state: TaskState,
    /// The parts of the status message.
    pub message: Option<Vec<StandardPart>>,
    /// The handler's result, without its `result` wrapper, once the task completed with one.
    pub result: Option<HandlerValue<'a>>,
}

/// A value of the handler's output and its type.
#[derive(Debug, Clone, Copy)]
pub struct HandlerValue<'a> {
    pub graph: &'a SchemaGraph,
    pub ty: &'a SchemaType,
    pub value: &'a SchemaValue,
}

/// The task view of an invocation in `state` with `outcome`. `declared_error` says whether the
/// handler's output is a `result<X, E>`, and `rejected_case` is the case of `E` named
/// `rejected`. `open_input` says whether the invocation has an open input promise, which makes
/// an unfinished task INPUT_REQUIRED; a promise outlives the invocation that created it, so it
/// never changes the state of a finished one.
pub fn task_view<'a>(
    state: InvocationState,
    outcome: Option<&'a InvocationOutcome>,
    declared_error: bool,
    rejected_case: Option<u32>,
    open_input: bool,
) -> Result<TaskView<'a>, String> {
    let unfinished = |state| TaskView {
        state,
        message: None,
        result: None,
    };
    match state {
        _ if open_input && !state.is_terminal() => Ok(unfinished(TaskState::InputRequired)),
        InvocationState::Scheduled | InvocationState::Pending => {
            Ok(unfinished(TaskState::Submitted))
        }
        InvocationState::Running
        | InvocationState::Waiting
        | InvocationState::Retrying
        | InvocationState::Interrupted => Ok(unfinished(TaskState::Working)),
        InvocationState::Cancelled => Ok(unfinished(TaskState::Canceled)),
        InvocationState::Failed => match outcome {
            Some(InvocationOutcome::Failure(failure)) => Ok(failed_with_text(&failure.error)),
            other => Err(format!(
                "a failed method invocation has {}",
                outcome_kind(other)
            )),
        },
        InvocationState::Completed | InvocationState::BackgroundFailed => {
            let value = match outcome {
                Some(InvocationOutcome::Method(result)) => result.value.as_inner(),
                Some(InvocationOutcome::BackgroundFailure(InvocationBackgroundFailure {
                    value: Some(value),
                    ..
                })) => value.as_inner(),
                other => {
                    return Err(format!(
                        "a finished method invocation has {}",
                        outcome_kind(other)
                    ));
                }
            };
            let returned = HandlerValue {
                graph: value.graph(),
                ty: &value.graph().root,
                value: value.value(),
            };
            if declared_error {
                returned_result(returned, rejected_case)
            } else {
                Ok(TaskView {
                    state: TaskState::Completed,
                    message: None,
                    result: Some(returned),
                })
            }
        }
    }
}

/// The task view of a returned `result<X, E>`.
fn returned_result<'a>(
    returned: HandlerValue<'a>,
    rejected_case: Option<u32>,
) -> Result<TaskView<'a>, String> {
    let graph = returned.graph;
    let SchemaType::Result { spec, .. } =
        graph.resolve_ref(returned.ty).map_err(|e| e.to_string())?
    else {
        return Err("the handler's declared error output is not a result".to_string());
    };
    let SchemaValue::Result(result) = returned.value else {
        return Err("the handler's result value is not a result".to_string());
    };
    match result {
        ResultValuePayload::Ok { value } => Ok(TaskView {
            state: TaskState::Completed,
            message: None,
            result: match (spec.ok.as_deref(), value) {
                (Some(ty), Some(value)) => Some(HandlerValue { graph, ty, value }),
                (None, None) => None,
                _ => return Err("the handler's result does not match its type".to_string()),
            },
        }),
        ResultValuePayload::Err { value } => match (spec.err.as_deref(), value) {
            (Some(ty), Some(value)) => declared_error(graph, ty, value, rejected_case),
            (None, None) => Ok(TaskView {
                state: TaskState::Failed,
                message: None,
                result: None,
            }),
            _ => Err("the handler's declared error does not match its type".to_string()),
        },
    }
}

/// The task view of the declared error `value` of type `ty`.
fn declared_error<'a>(
    graph: &'a SchemaGraph,
    ty: &'a SchemaType,
    value: &'a SchemaValue,
    rejected_case: Option<u32>,
) -> Result<TaskView<'a>, String> {
    let ended = |rejected: bool, message| TaskView {
        state: if rejected {
            TaskState::Rejected
        } else {
            TaskState::Failed
        },
        message,
        result: None,
    };
    match (graph.resolve_ref(ty).map_err(|e| e.to_string())?, value) {
        (
            SchemaType::Variant { cases, .. },
            SchemaValue::Variant(VariantValuePayload { case, payload }),
        ) => {
            let case_type = cases
                .get(*case as usize)
                .ok_or_else(|| format!("declared error case {case} is out of range"))?;
            let rejected = rejected_case == Some(*case);
            let message = match (case_type.payload.as_ref(), payload) {
                (Some(payload_type), Some(payload)) => Some(message_parts(
                    graph,
                    (!rejected).then_some(case_type.name.as_str()),
                    payload_type,
                    payload,
                )?),
                (None, None) if rejected => None,
                (None, None) => Some(vec![case_only_part(&case_type.name)]),
                _ => {
                    return Err(format!(
                        "declared error case {} does not match its type",
                        case_type.name
                    ));
                }
            };
            Ok(ended(rejected, message))
        }
        (SchemaType::Enum { cases, .. }, SchemaValue::Enum { case }) => {
            if rejected_case == Some(*case) {
                Ok(ended(true, None))
            } else {
                let name = cases
                    .get(*case as usize)
                    .ok_or_else(|| format!("declared error case {case} is out of range"))?;
                Ok(ended(false, Some(vec![case_only_part(name)])))
            }
        }
        _ => Ok(ended(false, Some(message_parts(graph, None, ty, value)?))),
    }
}

/// The kind of `outcome`, without its values, which hold agent data.
fn outcome_kind(outcome: Option<&InvocationOutcome>) -> &'static str {
    match outcome {
        None => "no outcome",
        Some(InvocationOutcome::Method(_)) => "a method result",
        Some(InvocationOutcome::Tool(_)) => "a tool result",
        Some(InvocationOutcome::Failure(_)) => "a failure",
        Some(InvocationOutcome::BackgroundFailure(failure)) if failure.value.is_none() => {
            "a background failure without a result"
        }
        Some(InvocationOutcome::BackgroundFailure(_)) => "a background failure",
    }
}

fn failed_with_text<'a>(error: &str) -> TaskView<'a> {
    TaskView {
        state: TaskState::Failed,
        message: Some(vec![StandardPart::Text {
            text: error.to_string(),
            annotations: PartAnnotations::default(),
        }]),
        result: None,
    }
}

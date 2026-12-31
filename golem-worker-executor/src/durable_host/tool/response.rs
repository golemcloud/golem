// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::{
    Accessor, Arc, AttachmentController, AttachmentObserver, DurableWorkerCtx, HasSelf,
    HostResponseEntityInvocation, ModelTypedSchemaValue, SerializableCustomToolError,
    SerializableEntityBodyExecution, SerializableToolError, SerializableToolInvocationResult,
    SerializableToolOperationTerminal, SerializableToolResultValue, SerializableToolRpcError,
    SerializableToolStructuredResult, ToolError, ToolInputDecodeFailure, ToolInvokeResponse,
    ToolOutputContract, TypedSchemaValue, WitRpcError, WorkerCtx, WorkerExecutorError,
    decode_graph, decode_value_with, encode_graph, encode_value_with_streams,
    is_equivalent_cross_graph, validate_graph, validate_value,
};
use crate::durable_host::schema_value_stream::StoreValueResolver;
use crate::services::HasWorker;
use golem_common::model::OplogIndex;
use golem_common::model::oplog::payload::types::RecordedToolResult;
use golem_common::schema::SchemaGraph;
use golem_schema::schema::wit::wire::SchemaValueTree;

pub(super) fn decode_typed_tool_value<Ctx: WorkerCtx>(
    value: TypedSchemaValue,
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<ModelTypedSchemaValue, ToolInputDecodeFailure> {
    let graph =
        decode_graph(&value.graph).map_err(|_| ToolInputDecodeFailure::InvalidSchemaGraph)?;
    let decoded = decode_value_with(value.value, ctx)
        .map_err(|_| ToolInputDecodeFailure::InvalidSchemaValue)?;
    Ok(ModelTypedSchemaValue::new(graph, decoded))
}

pub(super) fn encode_typed_tool_value<Ctx: WorkerCtx>(
    value: &ModelTypedSchemaValue,
    resolver: &mut StoreValueResolver<'_, Ctx>,
) -> Result<TypedSchemaValue, String> {
    Ok(TypedSchemaValue {
        graph: encode_graph(value.graph()).map_err(|error| error.to_string())?,
        value: encode_value_with_streams(value.value(), resolver)
            .map_err(|error| error.to_string())?,
    })
}

pub(crate) fn project_tool_error<Ctx: WorkerCtx>(
    error: SerializableToolError,
    resolver: &mut StoreValueResolver<'_, Ctx>,
) -> WitRpcError {
    let error = match error {
        SerializableToolError::InvalidToolName(value) => ToolError::InvalidToolName(value),
        SerializableToolError::InvalidCommandPath(value) => ToolError::InvalidCommandPath(value),
        SerializableToolError::InvalidInput(value) => ToolError::InvalidInput(value),
        SerializableToolError::ConstraintViolation(value) => ToolError::ConstraintViolation(value),
        SerializableToolError::InvalidResult(value) => ToolError::InvalidResult(value),
        SerializableToolError::CustomError(value) => {
            match encode_typed_tool_value(&value.payload, resolver) {
                Ok(payload) => {
                    ToolError::CustomError(golem_schema::schema::wit::wire::CustomToolError {
                        name: value.name,
                        payload,
                    })
                }
                Err(error) => return WitRpcError::ProtocolError(error),
            }
        }
    };
    WitRpcError::RemoteToolError(error)
}

pub(super) fn project_tool_rpc_error<Ctx: WorkerCtx>(
    error: SerializableToolRpcError,
    resolver: &mut StoreValueResolver<'_, Ctx>,
) -> WitRpcError {
    match error {
        SerializableToolRpcError::ProtocolError(value) => WitRpcError::ProtocolError(value),
        SerializableToolRpcError::Denied(value) => WitRpcError::Denied(value),
        SerializableToolRpcError::NotFound(value) => WitRpcError::NotFound(value),
        SerializableToolRpcError::RemoteInternalError(value) => {
            WitRpcError::RemoteInternalError(value)
        }
        SerializableToolRpcError::RemoteToolError(error) => project_tool_error(*error, resolver),
        SerializableToolRpcError::Cancelled => {
            WitRpcError::Cancelled("tool invocation was cancelled".to_string())
        }
        SerializableToolRpcError::ResourceExhausted(value) => WitRpcError::ResourceExhausted(value),
    }
}

/// The typed result of a call to the next layer, which middleware can return as its own.
pub(super) fn project_underlying_response<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    response: ToolInvokeResponse,
    start: Option<OplogIndex>,
) -> Result<Option<TypedSchemaValue>, WitRpcError>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    project_response(accessor, response, start, encode_typed_tool_value)
}

/// The value of the result of a tool call. The caller knows its declared type.
pub(super) fn project_tool_response<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    response: ToolInvokeResponse,
    start: Option<OplogIndex>,
) -> Result<Option<SchemaValueTree>, WitRpcError>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    project_response(accessor, response, start, |result, resolver| {
        encode_value_with_streams(result.value(), resolver).map_err(|error| error.to_string())
    })
}

fn project_response<U, Ctx, T>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    response: ToolInvokeResponse,
    start: Option<OplogIndex>,
    encode: impl FnOnce(&ModelTypedSchemaValue, &mut StoreValueResolver<'_, Ctx>) -> Result<T, String>,
) -> Result<Option<T>, WitRpcError>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    accessor.with(|mut access| {
        let mut resolver = StoreValueResolver::for_tool_reply(access.get(), start, 0);
        response
            .map_err(|error| project_tool_rpc_error(error, &mut resolver))?
            .result
            .map(|result| encode(&result, &mut resolver))
            .transpose()
            .map_err(WitRpcError::ProtocolError)
    })
}

/// The result of a recorded terminal that needs no stream session. `declared` is the schema of a
/// success.
pub(super) fn decode_tool_terminal(
    response: HostResponseEntityInvocation,
    declared: Option<&SchemaGraph>,
) -> Result<ToolInvokeResponse, WorkerExecutorError> {
    decode_tool_result(
        response
            .terminal
            .result
            .into_inline(declared)
            .map_err(WorkerExecutorError::runtime)?,
    )
}

pub(super) fn decode_tool_result(
    result: Result<SerializableToolStructuredResult, SerializableToolRpcError>,
) -> Result<ToolInvokeResponse, WorkerExecutorError> {
    match result {
        Ok(result) => {
            let result = result
                .result
                .map(SerializableToolResultValue::into_typed)
                .transpose()
                .map_err(|error| {
                    WorkerExecutorError::runtime(format!(
                        "invalid durable tool result payload: {error}"
                    ))
                })?;
            Ok(Ok(SerializableToolInvocationResult {
                result: result.map(Box::new),
            }))
        }
        Err(error) => Ok(Err(error)),
    }
}

fn unrequested_tool_cancellation() -> SerializableToolRpcError {
    SerializableToolRpcError::RemoteInternalError(
        "tool returned cancelled without its own committed cancel request".to_string(),
    )
}

/// What a tool body that returned cancelled reports.
pub enum ToolCancelledResult {
    Decided(SerializableToolRpcError),
    /// A completed replay reports what the terminal of the entity `Start` at `start_index`
    /// records: the cancel request registry drops the requests of settled invocations, so it
    /// cannot tell again whether the request was committed.
    Recorded {
        replay: crate::durable_host::replay_state::ReplayState,
        oplog: Arc<dyn crate::services::oplog::Oplog>,
        start_index: golem_common::model::OplogIndex,
    },
}

impl ToolCancelledResult {
    pub async fn resolve(self) -> Result<SerializableToolRpcError, WorkerExecutorError> {
        let (replay, oplog, start_index) = match self {
            Self::Decided(result) => return Ok(result),
            Self::Recorded {
                replay,
                oplog,
                start_index,
            } => (replay, oplog, start_index),
        };
        use crate::services::oplog::OplogOps;
        let rejection = unrequested_tool_cancellation();
        let recorded = match replay.visible_terminal_entry(start_index).await? {
            Some(golem_common::model::oplog::OplogEntry::End {
                response: Some(response),
                ..
            }) => {
                let response = oplog.download_payload(response).await.map_err(|error| {
                    WorkerExecutorError::runtime(format!(
                        "recorded tool terminal cannot be downloaded: {error}"
                    ))
                })?;
                let response: HostResponseEntityInvocation =
                    response.try_into().map_err(|actual| {
                        WorkerExecutorError::unexpected_oplog_entry(
                            start_index,
                            "tool invocation terminal response",
                            actual,
                        )
                    })?;
                response.terminal.result
            }
            _ => return Ok(SerializableToolRpcError::Cancelled),
        };
        // Any other recorded result diverges at the exact terminal validation of the replay.
        Ok(match recorded {
            RecordedToolResult::Failure(recorded) if recorded == rejection => rejection,
            _ => SerializableToolRpcError::Cancelled,
        })
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Live, a tool body that returned cancelled reports `Cancelled` only when its own cancel
    /// request is committed, and otherwise a rejection.
    pub fn tool_cancelled_result(&self) -> ToolCancelledResult {
        if self.state.store_replay_state.initial_entity_mode()
            == Some(golem_common::model::entity::InvocationExecutionMode::ReplayingCompleted)
            && let Some(start_index) = self.entity_parent_start_index()
        {
            return ToolCancelledResult::Recorded {
                replay: self.state.replay_state.clone(),
                oplog: self.state.oplog.clone(),
                start_index,
            };
        }
        ToolCancelledResult::Decided(
            if self.cancel_scope().is_some_and(|scope| {
                self.public_state
                    .worker()
                    .cancel_requests()
                    .is_requested(&scope)
            }) {
                SerializableToolRpcError::Cancelled
            } else {
                unrequested_tool_cancellation()
            },
        )
    }
}

/// Decodes a tool body's error, or `None` for [`ToolError::Cancelled`], whose report the caller
/// resolves with [`DurableWorkerCtx::tool_cancelled_result`].
pub(super) fn decode_guest_tool_error<Ctx: WorkerCtx>(
    error: ToolError,
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Option<SerializableToolRpcError> {
    let error = match error {
        ToolError::Cancelled => return None,
        ToolError::InvalidToolName(value) => SerializableToolError::InvalidToolName(value),
        ToolError::InvalidCommandPath(value) => SerializableToolError::InvalidCommandPath(value),
        ToolError::InvalidInput(value) => SerializableToolError::InvalidInput(value),
        ToolError::ConstraintViolation(value) => SerializableToolError::ConstraintViolation(value),
        ToolError::InvalidResult(value) => SerializableToolError::InvalidResult(value),
        ToolError::CustomError(value) => match decode_typed_tool_value(value.payload, ctx) {
            Ok(payload) => {
                SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
                    name: value.name,
                    payload,
                }))
            }
            Err(_) => {
                return Some(SerializableToolRpcError::ProtocolError(
                    "tool guest returned an invalid custom-error payload".to_string(),
                ));
            }
        },
    };
    Some(SerializableToolRpcError::RemoteToolError(Box::new(error)))
}

pub(super) fn validate_declared_tool_error(
    error: SerializableToolRpcError,
    contract: &ToolOutputContract,
    allow_undeclared_custom_error: bool,
) -> SerializableToolRpcError {
    let SerializableToolRpcError::RemoteToolError(tool_error) = error else {
        return error;
    };
    let SerializableToolError::CustomError(custom) = tool_error.as_ref() else {
        return SerializableToolRpcError::RemoteToolError(tool_error);
    };
    let Some(declared) = contract.errors.iter().find(|case| case.name == custom.name) else {
        if allow_undeclared_custom_error
            && validate_graph(custom.payload.graph()).is_ok()
            && validate_value(
                custom.payload.graph(),
                &custom.payload.graph().root,
                custom.payload.value(),
            )
            .is_ok()
        {
            return SerializableToolRpcError::RemoteToolError(tool_error);
        }
        return SerializableToolRpcError::RemoteToolError(Box::new(
            SerializableToolError::InvalidResult(format!(
                "tool returned undeclared custom error '{}'",
                custom.name
            )),
        ));
    };
    if !is_equivalent_cross_graph(
        custom.payload.graph(),
        &custom.payload.graph().root,
        &declared.payload,
        &declared.payload.root,
    ) || validate_value(
        custom.payload.graph(),
        &custom.payload.graph().root,
        custom.payload.value(),
    )
    .is_err()
    {
        return SerializableToolRpcError::RemoteToolError(Box::new(
            SerializableToolError::InvalidResult(format!(
                "payload for custom error '{}' does not match its declared schema",
                custom.name
            )),
        ));
    }
    SerializableToolRpcError::RemoteToolError(tool_error)
}

/// Checks a successful result against the declared schema and returns its value with that schema.
///
/// The provider's schema can differ from the declared one in metadata, such as doc comments. Only
/// the declared schema is recorded, so a live caller must not see the provider's.
pub(super) fn validate_declared_tool_result(
    result: Option<ModelTypedSchemaValue>,
    contract: &ToolOutputContract,
) -> Result<Option<ModelTypedSchemaValue>, SerializableToolRpcError> {
    match (result, contract.result.as_ref()) {
        (None, None) => Ok(None),
        (Some(value), Some(declared))
            if is_equivalent_cross_graph(
                value.graph(),
                &value.graph().root,
                declared,
                &declared.root,
            ) && validate_value(value.graph(), &value.graph().root, value.value()).is_ok() =>
        {
            let (_, value) = value.into_parts();
            Ok(Some(ModelTypedSchemaValue::new(declared.clone(), value)))
        }
        _ => Err(SerializableToolRpcError::RemoteToolError(Box::new(
            SerializableToolError::InvalidResult(
                "tool result does not match the selected command's declared result".to_string(),
            ),
        ))),
    }
}

pub(super) fn validate_native_tool_output(
    result: Result<SerializableToolStructuredResult, SerializableToolRpcError>,
    contract: &ToolOutputContract,
) -> Result<SerializableToolStructuredResult, SerializableToolRpcError> {
    match result {
        Ok(result) => {
            let invalid_payload = |_| {
                SerializableToolRpcError::RemoteToolError(Box::new(
                    SerializableToolError::InvalidResult(
                        "native tool returned an invalid result payload".to_string(),
                    ),
                ))
            };
            let typed = result
                .result
                .map(SerializableToolResultValue::into_typed)
                .transpose()
                .map_err(invalid_payload)?;
            Ok(SerializableToolStructuredResult {
                result: validate_declared_tool_result(typed, contract)?
                    .as_ref()
                    .map(SerializableToolResultValue::from_typed)
                    .transpose()
                    .map_err(invalid_payload)?,
            })
        }
        Err(error) => Err(validate_declared_tool_error(error, contract, false)),
    }
}

/// The response of a body that ran and returned `result`, whose success has the declared schema.
pub(super) fn executed_tool_response(
    result: Result<SerializableToolStructuredResult, SerializableToolRpcError>,
) -> HostResponseEntityInvocation {
    HostResponseEntityInvocation {
        terminal: SerializableToolOperationTerminal {
            body_execution: SerializableEntityBodyExecution::Executed,
            result: RecordedToolResult::inline(result),
            admission_refusal: None,
        },
    }
}

pub(super) fn output_limit_error(
    channel: &str,
    host_resource_exhausted: bool,
) -> Option<SerializableToolRpcError> {
    host_resource_exhausted.then(|| {
        SerializableToolRpcError::ResourceExhausted(format!(
            "tool {channel} exceeded the attachment byte limit"
        ))
    })
}

pub(super) fn first_output_limit_error(
    stdout: Option<&AttachmentObserver>,
    stderr: Option<&AttachmentObserver>,
) -> Option<SerializableToolRpcError> {
    [("stdout", stdout), ("stderr", stderr)]
        .into_iter()
        .find_map(|(channel, observer)| {
            output_limit_error(
                channel,
                observer
                    .and_then(AttachmentObserver::terminal_snapshot)
                    .is_some_and(|terminal| terminal.host_resource_exhausted),
            )
        })
}

pub(super) fn publish_output_completions(
    stdout_completion_only: bool,
    stderr_completion_only: bool,
    stdout: Option<&AttachmentController>,
    stderr: Option<&AttachmentController>,
) {
    if stdout_completion_only && let Some(stdout) = stdout {
        stdout.publish_completion();
    }
    if stderr_completion_only && let Some(stderr) = stderr {
        stderr.publish_completion();
    }
}

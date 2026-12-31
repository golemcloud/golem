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

use super::attachment::{AttachmentStreamProducer, AttachmentStreamRead};
use super::{
    SerializableToolError, SerializableToolResultValue, SerializableToolRpcError,
    SerializableToolStructuredResult, ToolInvokeResponse,
};
use crate::durable_host::durable_session::StreamSession;
use crate::durable_host::schema_value_stream::contains_stream;
use crate::durable_host::stream_bus::{LiveStreamPublishError, LiveStreamPublisher};
use crate::durable_host::stream_transport::{FrontendInterrupt, SourceLifecycle};
use crate::durable_host::tail_work::TailActivity;
use crate::services::HasOplog;
use crate::worker::Worker;
use crate::worker::suspension::RuntimeSource;
use crate::worker::tasks::NativeReconstructionSpawner;
use crate::workerctx::WorkerCtx;
use futures::FutureExt;
use golem_common::model::component::ComponentRevision;
use golem_common::model::durable_stream::{
    SessionStreamRole, StreamRegistrationInvocation, StreamSessionKey,
};
use golem_common::model::entity::EntityInvocationScope;
use golem_common::model::oplog::payload::HostResponseEntityInvocation;
use golem_common::model::oplog::payload::types::RecordedToolResult;
use golem_common::schema::{SchemaGraph, SchemaValue, TypedSchemaValue};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::future::Future;
use std::sync::Arc;
use std::task::Poll;
use tokio::sync::oneshot;
use wasmtime::component::Accessor;

pub(super) struct AttachmentStreamRelay {
    pub source: AttachmentStreamProducer,
    pub publisher: LiveStreamPublisher<SchemaValue>,
    pub lifecycle: Arc<SourceLifecycle>,
    pub runtime_source: Option<RuntimeSource>,
    pub runtime_teardown: Arc<dyn Fn() -> bool + Send + Sync + 'static>,
    pub interrupt: FrontendInterrupt,
    pub finished: bool,
}

impl AttachmentStreamRelay {
    pub(super) async fn run(mut self) -> anyhow::Result<()> {
        let mut activity = self
            .runtime_source
            .as_ref()
            .map(RuntimeSource::external_activity);
        let mut cutoff = Box::pin(
            self.lifecycle
                .source_cancellation()
                .cancelled_owned()
                .fuse(),
        );
        let mut accepted = 0;
        let relay = async {
            loop {
                // Cancellation still permits the recorded prefix. Poll both signals with
                // the read's waker so cutoff also releases a source that produces no item.
                let read = std::future::poll_fn(|cx| {
                    let _ = cutoff.as_mut().poll(cx);
                    match self.lifecycle.poll_native_allowance(accepted, cx) {
                        Poll::Pending => Poll::Pending,
                        Poll::Ready(0) => Poll::Ready(Ok(None)),
                        Poll::Ready(_) => self.source.poll_read(cx).map(|item| item.map(Some)),
                    }
                });
                let item = match (&mut activity, &self.runtime_source) {
                    (Some(activity), Some(source)) => activity.receive(source, read).await,
                    _ => read.await,
                }
                .map_err(anyhow::Error::from)?;
                let Some(item) = item else {
                    return Ok(true);
                };
                if (self.runtime_teardown)() {
                    return Ok(false);
                }
                let publication = match item {
                    AttachmentStreamRead::Chunk { bytes, .. } => {
                        let mut result = Ok(0);
                        for byte in bytes {
                            let allowance = std::future::poll_fn(|cx| {
                                let _ = cutoff.as_mut().poll(cx);
                                self.lifecycle.poll_native_allowance(accepted, cx)
                            })
                            .await;
                            if allowance == 0 {
                                return Ok(true);
                            }
                            result = self.publisher.publish_item(SchemaValue::U8(byte)).await;
                            if result.is_err() {
                                break;
                            }
                            accepted += 1;
                        }
                        result.map(|_| false)
                    }
                    AttachmentStreamRead::Failure { failure, .. } => {
                        let terminal = AttachmentStreamProducer::failure_terminal(failure);
                        self.publisher
                            .publish_terminal(terminal.authored_by, terminal.terminal)
                            .await
                            .map(|_| true)
                    }
                    AttachmentStreamRead::Terminal {
                        result: wasmtime::component::StreamResult::Cancelled,
                        ..
                    } => return Ok(false),
                    AttachmentStreamRead::Terminal { .. } => {
                        self.publisher.publish_end().await.map(|_| true)
                    }
                };
                match publication {
                    Ok(false) => {}
                    Ok(true) | Err(LiveStreamPublishError::Closed) => return Ok(true),
                    Err(error) => anyhow::bail!("failed to relay tool bytes: {error:?}"),
                }
            }
        };
        let completed = tokio::select! {
            biased;
            _ = self.lifecycle.cancelled() => false,
            kind = &mut self.interrupt => return Err(kind.into()),
            result = relay => result?,
        };
        if completed {
            self.finished = true;
            self.lifecycle.finish();
        }
        Ok(())
    }
}

impl Drop for AttachmentStreamRelay {
    fn drop(&mut self) {
        // Store loss leaves reconstruction to the attachment's durable history.
        if !self.finished {
            self.lifecycle.abort();
        }
    }
}

pub(super) struct MaterializeResponse {
    pub streams: StreamSession,
    pub revision: ComponentRevision,
    pub response: ToolInvokeResponse,
    pub completed: oneshot::Sender<Result<HostResponseEntityInvocation, WorkerExecutorError>>,
    pub activity: TailActivity,
    pub output_tasks: NativeReconstructionSpawner,
}

impl MaterializeResponse {
    pub(super) async fn run<Ctx: WorkerCtx>(
        self,
        _accessor: &Accessor<Ctx>,
    ) -> wasmtime::Result<()> {
        let Self {
            streams,
            revision,
            response,
            completed,
            activity: _activity,
            output_tasks,
        } = self;
        let result = async {
            let response =
                materialize_response(&streams, revision, response, &output_tasks).await?;
            Ok(HostResponseEntityInvocation {
                terminal: super::SerializableToolOperationTerminal {
                    body_execution: super::SerializableEntityBodyExecution::Executed,
                    result: response,
                    admission_refusal: None,
                },
            })
        }
        .await;
        let _ = completed.send(result);
        Ok(())
    }
}

pub(super) async fn session<Ctx: WorkerCtx>(
    worker: &Arc<Worker<Ctx>>,
    scope: &EntityInvocationScope,
) -> Result<StreamSession, WorkerExecutorError> {
    let owner = worker.get_initial_worker_metadata();
    let key = StreamSessionKey {
        callee_environment_id: owner.environment_id,
        callee: owner.agent_id,
        callee_fingerprint: owner.fingerprint,
        idempotency_key: *scope.stream_session_idempotency_key(),
    };
    let mut consumer = key.clone();
    consumer.idempotency_key =
        uuid::Uuid::new_v5(&key.idempotency_key.0, b"golem:tool-result-consumer:v1").into();
    Ok(StreamSession::new(
        worker.durable_stream_producer().await?,
        worker.oplog(),
        StreamRegistrationInvocation::Local(key.idempotency_key),
        [],
    )
    .with_consumer_invocation(consumer)
    .with_consumer_journal(worker.durable_stream_consumer_journal())
    .with_entity_parent_start_index(Some(scope.invocation_id().start_index())))
}

pub(super) async fn materialize_input(
    streams: &StreamSession,
    revision: Option<ComponentRevision>,
    input: &TypedSchemaValue,
) -> Result<TypedSchemaValue, WorkerExecutorError> {
    if !contains_stream(input.value()) {
        return Ok(input.clone());
    }
    let revision = revision.ok_or_else(|| {
        WorkerExecutorError::invalid_request(
            "materializing typed input streams requires an executing component",
        )
    })?;
    let materialized = streams
        .materialize_agent_input(input.value(), input.graph(), &input.graph().root, revision)
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
    let value = streams
        .decode_initial(
            materialized.value,
            &materialized.mappings,
            SessionStreamRole::Input,
        )
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
    Ok(TypedSchemaValue::new(input.graph().clone(), value))
}

fn payload(response: &mut ToolInvokeResponse) -> Option<&mut TypedSchemaValue> {
    match response {
        Ok(result) => result.result.as_deref_mut(),
        Err(SerializableToolRpcError::RemoteToolError(error)) => match error.as_mut() {
            SerializableToolError::CustomError(error) => Some(&mut error.payload),
            _ => None,
        },
        _ => None,
    }
}

/// The typed result of a recorded terminal. `declared` is the schema of a success.
pub(super) async fn restore_response(
    streams: &StreamSession,
    response: RecordedToolResult,
    declared: Option<&SchemaGraph>,
) -> Result<ToolInvokeResponse, WorkerExecutorError> {
    let resolve = async |reference| {
        streams
            .resolve_remote_result(&reference)
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
    };
    match response {
        RecordedToolResult::RemoteSuccess(reference) => {
            let declared = declared.ok_or_else(|| {
                WorkerExecutorError::runtime("recorded tool result has no declared schema")
            })?;
            Ok(Ok(super::SerializableToolInvocationResult {
                result: Some(Box::new(TypedSchemaValue::new(
                    declared.clone(),
                    resolve(reference).await?,
                ))),
            }))
        }
        RecordedToolResult::RemoteCustomError {
            reference,
            name,
            graph,
        } => Ok(Err(SerializableToolRpcError::RemoteToolError(Box::new(
            SerializableToolError::CustomError(Box::new(super::SerializableCustomToolError {
                name,
                payload: TypedSchemaValue::new(*graph, resolve(reference).await?),
            })),
        )))),
        inline => super::response::decode_tool_result(
            inline
                .into_inline(declared)
                .map_err(WorkerExecutorError::runtime)?,
        ),
    }
}

pub(super) async fn materialize_response(
    streams: &StreamSession,
    revision: ComponentRevision,
    mut response: ToolInvokeResponse,
    output_tasks: &NativeReconstructionSpawner,
) -> Result<RecordedToolResult, WorkerExecutorError> {
    let custom_error = match &response {
        Err(SerializableToolRpcError::RemoteToolError(error)) => match error.as_ref() {
            SerializableToolError::CustomError(error) => Some(error.name.clone()),
            _ => None,
        },
        _ => None,
    };
    if let Some(value) = payload(&mut response)
        && contains_stream(value.value())
    {
        let graph = value.graph().clone();
        let value = value.value().clone();
        streams
            .spawn_materialize_result(value, &graph, &graph.root, revision, None, output_tasks)?
            .await
            .map_err(|_| {
                WorkerExecutorError::runtime("tool result materialization owner stopped")
            })??;
        let reference = streams
            .remote_result_reference()
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            .ok_or_else(|| {
                WorkerExecutorError::runtime("materialized tool result has no journal record")
            })?;
        return Ok(match custom_error {
            Some(name) => RecordedToolResult::RemoteCustomError {
                reference,
                name,
                graph: Box::new(graph),
            },
            None => RecordedToolResult::RemoteSuccess(reference),
        });
    }
    Ok(RecordedToolResult::inline(match response {
        Ok(result) => Ok(SerializableToolStructuredResult {
            result: result
                .result
                .as_deref()
                .map(SerializableToolResultValue::from_typed)
                .transpose()
                .map_err(WorkerExecutorError::runtime)?,
        }),
        Err(error) => Err(error),
    }))
}

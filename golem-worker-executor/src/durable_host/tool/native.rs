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

use super::ToolAccess;
use super::streams::AttachmentStreamRelay;
use super::{
    Arc, AttachmentController, ByteStreamFailure, DurabilityHost, DurableInputEndpoint,
    DurableStreamHandle, EntityBodyFinalization, EntityBodyOutcome, EntityCallMode,
    EntityInvocationKeyContext, FromSchema, Future, GuestCallSettlementError, HasNativeToolCatalog,
    HasWorker, HostResponseEntityInvocation, InterruptKind, IntoTypedSchemaValue,
    LiveStreamEndpoint, NativeToolInvocation, NativeToolKey, NativeToolTask, Resource,
    RetainedEntityStore, RetainedNativeContext, SchemaGraph, SchemaType, SchemaValueStream,
    SerializableEntityBodyExecution, SerializableToolOperationTerminal, SerializableToolRpcError,
    SessionError, SessionStreamRole, StreamSession, ToolBodyStdin, ToolCallDispatch, ToolCallStdin,
    ToolCallTarget, ToolInvocationAttempt, ToolInvocationInput, ToolInvocationOutput,
    ToolOutputWriterEntry, ToolSidecarInvocation, Weak, WorkerCtx, WorkerCtxExecutable,
    WorkerExecutorError, admit_tool_response_secret_holds, anyhow, cleanup_failed_tool_dispatch,
    close_stdin, create_output_attachment, dispatch_tool_attempt, durability,
    encode_tool_operation_terminal, encode_tool_terminal, first_output_limit_error, mcp,
    native_output_handles, operation, reject_output, spawn_tool_execution,
    tool_rpc_for_current_owner, validate_native_tool_output,
};
use crate::durable_host::stream_transport::accounted_relay_stream_pair;
use crate::workerctx::EntityCallIdentity;

/// Runs an accepted external tool invocation against the actual primary context. The caller
/// retains the context and its reconstruction task owner and drives their lifecycle.
pub async fn invoke_external_tool_host<Ctx: WorkerCtx>(
    context: &crate::durable_host::concurrent::SharedDurableContext<Ctx>,
    tasks: &crate::worker::tasks::NativeReconstructionSpawner,
    activation: Arc<super::ToolActivationSnapshot>,
    tool_name: super::ToolName,
    command_path: Vec<String>,
    input: super::ModelTypedSchemaValue,
    stdin: bool,
    stdout: bool,
    stderr: bool,
    caller: golem_common::model::caller::Caller,
    env_overlay: golem_common::model::entity::EnvOverlay,
) -> anyhow::Result<super::ToolInvokeResponse> {
    let (result, received) = super::oneshot::channel();
    let task = NativeToolTask {
        activation,
        tool_name,
        command_path,
        input,
        stdin,
        stdout,
        stderr,
        caller,
        env_overlay,
        result,
    };
    let access = super::access::NativeToolAccess::new(context.clone(), tasks.clone());
    let captured = context.with_ctx(|ctx| ctx.attribution.capture());
    captured
        .run(task.run(&access))
        .await
        .map_err(anyhow::Error::from)?;
    received
        .await
        .map_err(|_| anyhow!("native tool task ended without a result"))
}

pub(super) async fn invoke_native_tool<Ctx: WorkerCtx>(
    worker: Arc<crate::worker::Worker<Ctx>>,
    owner_component_metadata: Option<Arc<golem_service_base::model::component::Component>>,
    scope: golem_common::model::entity::EntityInvocationScope,
    registration: &crate::worker::entity_slot::EntitySlotRegistration,
    invocation: ToolSidecarInvocation,
    operation: operation::OwnerToolOperation,
    cancellation: Option<tokio_util::sync::CancellationToken>,
    runner_abort: tokio_util::sync::CancellationToken,
) -> (
    Result<EntityBodyOutcome<HostResponseEntityInvocation>, WorkerExecutorError>,
    Option<Box<dyn RetainedEntityStore>>,
) {
    let source = scope.activation().source();
    let output_contract = invocation.output_contract.clone();
    let golem_common::model::entity::EntityActivationSource::Host {
        host_tool_id,
        implementation_version,
    } = source
    else {
        return (
            Err(WorkerExecutorError::runtime(
                "native runner requires a host activation",
            )),
            None,
        );
    };
    let key = NativeToolKey {
        host_tool_id: host_tool_id.clone(),
        implementation_version: implementation_version.clone(),
    };
    let golem_common::model::entity::EntityActivationPolicy::Tool {
        binding,
        mcp_import,
        ..
    } = scope.activation().policy()
    else {
        return (
            Err(WorkerExecutorError::runtime(
                "native tool activation does not contain a tool binding",
            )),
            None,
        );
    };
    let handler = if mcp_import.is_some() {
        None
    } else {
        let Some(registration) = worker.native_tool_catalog().get(&key) else {
            return (
                Err(WorkerExecutorError::runtime(format!(
                    "native tool implementation '{:?}@{}' is not installed",
                    key.host_tool_id, key.implementation_version
                ))),
                None,
            );
        };
        if let Err(error) = registration.validate_dispatch(binding) {
            return (Err(WorkerExecutorError::runtime(error)), None);
        }
        Some(registration.handler)
    };
    let executable = WorkerCtxExecutable::Native {
        host_tool_id: host_tool_id.clone(),
        implementation_version: implementation_version.clone(),
    };
    let (filesystem, drain) = match worker
        .owner_runtime_resources()
        .filesystem_generation_handle()
    {
        Ok(filesystem) => filesystem.for_invocation(),
        Err(error) => return (Err(error), None),
    };
    let mut ctx = match await_native_entity_body(
        &runner_abort,
        Some(registration.cancellation()),
        Default::default(),
        worker.create_entity_context(
            golem_common::model::entity::OwnerRuntime::Entity(scope.activation().entity()),
            scope.mode(),
            scope.activation().filesystem(),
            executable,
            scope.activation().clone(),
            owner_component_metadata,
            scope.authority_wallet().to_vec(),
            Some(scope.invocation_id().start_index()),
            filesystem,
        ),
    )
    .await
    {
        Ok(EntityBodyOutcome::Completed(ctx)) => ctx,
        Ok(EntityBodyOutcome::Cancelled) => {
            drain.close_and_drain().await;
            return (Ok(EntityBodyOutcome::Cancelled), None);
        }
        Err(error) => {
            drain.close_and_drain().await;
            return (Err(error), None);
        }
    };
    if let Err(error) = registration
        .attach_linear_memory(ctx.durable_ctx().linear_memory_tracker())
        .and_then(|_| {
            ctx.set_entity_invocation_scope(Some((
                scope.clone(),
                EntityCallIdentity::new(invocation.caller.clone()),
            )))
        })
        .and_then(|_| {
            ctx.durable_ctx_mut()
                .set_entity_tool_operation(operation.clone())
        })
    {
        drop(ctx);
        drain.close_and_drain().await;
        return (Err(error), None);
    }
    if let Some(cancellation) = cancellation.clone()
        && let Err(error) = ctx
            .durable_ctx_mut()
            .set_entity_cancellation(cancellation.clone())
    {
        drop(ctx);
        drain.close_and_drain().await;
        return (Err(error), None);
    }
    let tasks = match crate::worker::tasks::NativeReconstructionTasks::new(&worker.tasks) {
        Ok(tasks) => tasks,
        Err(error) => {
            drop(ctx);
            drain.close_and_drain().await;
            return (Err(error), None);
        }
    };
    let spawner = tasks.spawner();
    let monitor = tasks.monitor();
    let finalization = ctx.durable_ctx().entity_body_finalization.clone();
    let mut retained = RetainedNativeContext::new(
        ctx,
        registration.clone(),
        worker.owner_execution(),
        crate::worker::owner_lane::OwnerInvocationId::Entity(scope.invocation_id().clone()),
        tasks,
    );
    let stdout_controller = invocation
        .stdout
        .as_ref()
        .map(ToolOutputWriterEntry::controller);
    let stdout_observer = stdout_controller
        .as_ref()
        .map(AttachmentController::observer);
    let stderr_observer = invocation
        .stderr
        .as_ref()
        .map(ToolOutputWriterEntry::controller)
        .as_ref()
        .map(AttachmentController::observer);
    let (stdout, stderr) = native_output_handles(
        invocation.stdout.as_ref(),
        invocation.stderr.as_ref(),
        &spawner,
    );
    let stdin = match invocation
        .stdin
        .map(|stdin| match stdin {
            ToolBodyStdin::Attachment(stdin) => retained
                .context_mut()
                .shared
                .with_ctx(|ctx| stdin.into_native(ctx, spawner.clone())),
            ToolBodyStdin::Durable(_) => Err(anyhow::anyhow!(
                "native tool body was given a durable stdin without its attachment"
            )),
        })
        .transpose()
    {
        Ok(stdin) => stdin,
        Err(error) => {
            drop(retained);
            drain.close_and_drain().await;
            return (Err(error.into()), None);
        }
    };
    let native_invocation = NativeToolInvocation {
        command_path: invocation.command_path,
        input: invocation.input,
        caller: invocation.caller,
        cancellation: retained.context_mut().cancellation(),
        stdin,
        stdout,
        stderr,
    };
    let replay = retained
        .context_mut()
        .shared
        .with_ctx(|ctx| ctx.state.replay_state.clone());
    // A body that fails keeps its writers until the failure has reserved their terminals.
    let mut outputs = [invocation.stdout, invocation.stderr];
    let body_outputs = &mut outputs;
    let completed = async move {
        let result = await_native_entity_body(
            &runner_abort,
            Some(registration.cancellation()),
            finalization,
            async {
                tokio::select! {
                    biased;
                    error = monitor.wait_for_failure() => Err(error),
                    error = monitor.wait_for_body_failure() => Err(error),
                    error = replay.await_disposal_admission_refusal(operation.clone()) => Err(error),
                    result = async {
                        match handler {
                            Some(handler) => handler.invoke(retained.context_mut(), native_invocation).await,
                            None => mcp::invoke(retained.context_mut(), native_invocation).await,
                        }
                    } => result,
                }
            },
        ).await;
        let result = match result {
            Ok(EntityBodyOutcome::Completed(Err(SerializableToolRpcError::Cancelled))) => retained
                .context_mut()
                .shared
                .with_ctx(|ctx| ctx.tool_cancelled_result())
                .resolve()
                .await
                .map(Err),
            Ok(EntityBodyOutcome::Completed(result)) => Ok(result),
            Ok(EntityBodyOutcome::Cancelled) => {
                retained.context_mut().close_cancellation();
                return (Ok(EntityBodyOutcome::Cancelled), Some(Box::new(retained) as Box<dyn RetainedEntityStore>));
            }
            Err(error) => Err(error),
        };
        let result = if result.is_ok() {
            match replay.disposal_admission_refusal(&operation).await {
                Ok(Some(refusal)) => Err(operation.reproduce_admission_refusal(refusal).await),
                Ok(None) => result,
                Err(error) => Err(error),
            }
        } else {
            result
        };
        if result.is_err() {
            durability::abort_producer_disposals(&mut retained.context_mut().shared).await;
        }
        let locally_cancelled = matches!(
            &result,
            Err(WorkerExecutorError::Interrupted { kind: InterruptKind::EntityCancellation })
        );
        if locally_cancelled {
            retained.context_mut().close_cancellation();
            return (Ok(EntityBodyOutcome::Cancelled), Some(Box::new(retained) as Box<dyn RetainedEntityStore>));
        }
        let parent_end = if result.is_ok() {
            // An output that the returned body left open ends as abandoned. The disposal records
            // that terminal, which its reader needs, as the disposal of a guest writer does.
            let disposed = retained.context_mut().shared.with_ctx(|ctx| {
                body_outputs
                    .iter_mut()
                    .filter_map(Option::take)
                    .try_for_each(|output| {
                        durability::dispose_producer(
                            ctx,
                            output.producer,
                            ByteStreamFailure::Abandoned,
                            false,
                        )
                    })
            });
            match disposed {
                Ok(()) => retained.prepare_parent_end().await,
                Err(error) => Err(error.into()),
            }
        } else {
            Ok(())
        };
        retained.context_mut().close_cancellation();
        let result = select_native_body_result(
            result,
            parent_end,
            operation.has_pending_live_admission_rejection().await,
        );
        let result = match result {
            Ok(result) => {
                if let Some(error) =
                    first_output_limit_error(stdout_observer.as_ref(), stderr_observer.as_ref())
                {
                    encode_tool_operation_terminal(Err(error)).await
                } else {
                    encode_tool_operation_terminal(validate_native_tool_output(
                        result,
                        &output_contract,
                    ))
                    .await
                }
            }
            Err(error) => Err(error),
        };
        if result.is_err() {
            durability::abort_producer_disposals(&mut retained.context_mut().shared).await;
        }
        let retained = Box::new(retained) as Box<dyn RetainedEntityStore>;
        (result.map(EntityBodyOutcome::Completed), Some(retained))
    }
    .await;
    if completed.1.is_none() {
        drain.close_and_drain().await;
    }
    if completed
        .0
        .as_ref()
        .is_err_and(crate::durable_host::is_tool_attachment_live_admission_rejection)
    {
        for output in outputs.iter().flatten() {
            output
                .controller()
                .reserve_owner_terminal(ByteStreamFailure::ResourceExhausted);
        }
    }
    completed
}

pub(super) fn guest_body_accepts_admission_rejection<T>(
    result: &Result<Result<T, wasmtime::Error>, GuestCallSettlementError>,
) -> bool {
    match result {
        Ok(Ok(_)) => true,
        Ok(Err(error))
        | Err(GuestCallSettlementError::Interrupted(error))
        | Err(GuestCallSettlementError::Trap(error)) => error.chain().any(|cause| {
            cause
                .downcast_ref::<WorkerExecutorError>()
                .is_some_and(crate::durable_host::is_tool_attachment_live_admission_rejection)
        }),
        Err(GuestCallSettlementError::Infrastructure(error)) => {
            crate::durable_host::is_tool_attachment_live_admission_rejection(error)
        }
    }
}

pub(super) fn select_native_body_result<T>(
    body: Result<T, WorkerExecutorError>,
    parent_end: Result<(), WorkerExecutorError>,
    live_admission_rejected: bool,
) -> Result<T, WorkerExecutorError> {
    let result = body.and_then(|value| parent_end.map(|()| value));
    if live_admission_rejected && result.is_ok() {
        return Err(crate::durable_host::tool_attachment_live_admission_rejected_error());
    }
    result
}

pub(super) async fn await_native_entity_body<T>(
    runner_abort: &tokio_util::sync::CancellationToken,
    lifecycle: Option<tokio_util::sync::CancellationToken>,
    finalization: EntityBodyFinalization,
    body: impl Future<Output = Result<T, WorkerExecutorError>>,
) -> Result<EntityBodyOutcome<T>, WorkerExecutorError> {
    if lifecycle.as_ref().is_some_and(|token| token.is_cancelled()) {
        return Err(WorkerExecutorError::Interrupted {
            kind: InterruptKind::Interrupt(golem_common::model::Timestamp::now_utc()),
        });
    }
    if runner_abort.is_cancelled() {
        return Ok(EntityBodyOutcome::Cancelled);
    }
    tokio::select! {
        biased;
        _ = async {
            match lifecycle {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        } => Err(WorkerExecutorError::Interrupted {
            kind: InterruptKind::Interrupt(golem_common::model::Timestamp::now_utc()),
        }),
        result = body => result.map(EntityBodyOutcome::Completed),
        _ = finalization.abortable(runner_abort) => Ok(EntityBodyOutcome::Cancelled),
    }
}

pub(super) async fn guest_trap_output_failure(
    operation: &operation::OwnerToolOperation,
    trap: crate::model::TrapType,
) -> ByteStreamFailure {
    if !operation.select_trap(trap).await {
        ByteStreamFailure::Cancelled
    } else {
        ByteStreamFailure::Failed("tool sidecar trapped".to_string())
    }
}

pub(super) fn resource_exhausted_terminal(
    body_execution: SerializableEntityBodyExecution,
) -> SerializableToolOperationTerminal {
    SerializableToolOperationTerminal {
        body_execution,
        admission_refusal: None,
        result: Err(SerializableToolRpcError::ResourceExhausted(
            "tool stdin exceeded the attachment byte limit".to_string(),
        ))
        .into(),
    }
}

pub(super) async fn resource_exhausted_without_body()
-> Result<HostResponseEntityInvocation, WorkerExecutorError> {
    encode_tool_terminal(
        resource_exhausted_terminal(SerializableEntityBodyExecution::Skipped),
        "failed to encode resource-exhausted tool terminal",
    )
    .await
}

pub(super) async fn resource_exhausted_after_body()
-> Result<HostResponseEntityInvocation, WorkerExecutorError> {
    encode_tool_terminal(
        resource_exhausted_terminal(SerializableEntityBodyExecution::Executed),
        "failed to encode resource-exhausted tool terminal",
    )
    .await
}

pub(super) fn native_output_runtime_teardown_probe(
    runtime_teardown: Arc<dyn Fn() -> bool + Send + Sync + 'static>,
    owner_operations: Weak<operation::OwnerToolOperations>,
) -> Arc<dyn Fn() -> bool + Send + Sync + 'static> {
    Arc::new(move || {
        runtime_teardown()
            || owner_operations
                .upgrade()
                .is_some_and(|owner| owner.selected_owner_failure().is_some())
    })
}

impl NativeToolTask {
    pub(super) async fn run<Ctx: WorkerCtx>(
        self,
        accessor: &impl ToolAccess<Ctx>,
    ) -> wasmtime::Result<()> {
        let Self {
            activation,
            tool_name,
            command_path,
            input,
            stdin: has_stdin,
            stdout: has_stdout,
            stderr: has_stderr,
            caller,
            env_overlay,
            result,
        } = self;
        let (worker, key) = accessor.with_tool(|mut access| {
            let ctx = access.get();
            (
                ctx.public_state.worker(),
                ctx.state.get_current_idempotency_key(),
            )
        });
        let key = key.ok_or_else(|| wasmtime::Error::msg("native tool has no invocation key"))?;
        let session = worker
            .native_tool_session(&key)
            .await
            .map_err(|error| wasmtime::Error::from_anyhow(error.into()))?;
        let input = if session.is_some() {
            ToolInvocationInput::from_value(input.value())
                .map_err(|error| wasmtime::Error::msg(error.to_string()))?
        } else {
            ToolInvocationInput {
                arguments: input,
                stdin: None,
            }
        };
        let output_handle = |role| {
            session.as_ref().and_then(|(prepared, streams)| {
                prepared
                    .stream_mappings
                    .iter()
                    .find(|mapping| mapping.role == role)
                    .and_then(|mapping| streams.handle(mapping.transport_stream_id))
            })
        };
        let stdout_handle = output_handle(SessionStreamRole::ToolStdout);
        let stderr_handle = output_handle(SessionStreamRole::ToolStderr);
        if input.stdin.is_some() != has_stdin
            || stdout_handle.is_some() != has_stdout
            || stderr_handle.is_some() != has_stderr
        {
            return Err(wasmtime::Error::msg(
                "native tool byte streams disagree with its accepted session",
            ));
        }
        // The durable stdin goes to the body as it is. A component body reads it itself, so
        // its reads are the body's recorded observations. A native body gets an attachment fed
        // from it once the call is accepted and its activation is known.
        let stdin = input
            .stdin
            .map(|stdin| {
                stdin
                    .take_host_endpoint::<DurableInputEndpoint>()
                    .map(|endpoint| ToolCallStdin::Durable(Box::new(endpoint)))
                    .map_err(wasmtime::Error::msg)
            })
            .transpose()?;
        let create_output = |handle: Option<DurableStreamHandle>| -> wasmtime::Result<_> {
            let Some((_, streams)) = &session else {
                return Ok((None, None));
            };
            let Some(handle) = handle else {
                return Ok((None, None));
            };
            let (output, consumer) =
                create_output_attachment(accessor, false).map_err(wasmtime::Error::from_anyhow)?;
            let (endpoint, relay) = accessor.with_tool(|mut access| -> wasmtime::Result<_> {
                let capacity = access.get().live_stream_event_capacity();
                let runtime_teardown = native_output_runtime_teardown_probe(
                    access.get().stream_runtime_teardown_probe(),
                    Arc::downgrade(&access.get().owner_execution.tool_operations()),
                );
                let interrupt = access.get().create_interrupt_signal();
                let runtime_source = access
                    .get()
                    .runtime_suspension
                    .as_ref()
                    .map(|runtime| runtime.source());
                let (publisher, endpoint) =
                    accounted_relay_stream_pair(capacity, runtime_source.clone())
                        .map_err(wasmtime::Error::msg)?;
                let relay = AttachmentStreamRelay {
                    source: consumer.into_stream_producer(),
                    publisher,
                    lifecycle: endpoint.lifecycle(),
                    runtime_source,
                    runtime_teardown,
                    interrupt,
                    finished: false,
                };
                Ok((endpoint, relay))
            })?;
            Ok((
                Some(output),
                Some((streams.clone(), handle, endpoint, relay)),
            ))
        };
        let (stdout, stdout_drain) = create_output(stdout_handle)?;
        let (stderr, stderr_drain) = create_output(stderr_handle)?;
        let (target, parent, attempt_ordinal, key_context) = accessor
            .with_tool(|mut access| {
                let ctx = access.get();
                let rpc = tool_rpc_for_current_owner(ctx, tool_name)?;
                let parent = ctx.owner_invocation_id()?;
                let next_ordinal = ctx
                    .state
                    .invocation_state_mut()
                    .tool_invocation_attempt_ordinals
                    .entry(parent.clone())
                    .or_default();
                let attempt_ordinal = *next_ordinal;
                *next_ordinal = next_ordinal
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("tool invocation attempt ordinal overflow"))?;
                let target = ToolCallTarget::Ambient(rpc);
                let key_context = EntityInvocationKeyContext::capture(ctx, attempt_ordinal)?;
                Ok::<_, anyhow::Error>((target, parent, attempt_ordinal, key_context))
            })
            .map_err(wasmtime::Error::from_anyhow)?;
        let stdout_rep = stdout.as_ref().map(Resource::rep);
        let stderr_rep = stderr.as_ref().map(Resource::rep);
        let parent_start_index = parent.start_index();
        let execute = async {
            let dispatch = dispatch_tool_attempt(
                accessor,
                ToolInvocationAttempt {
                    target,
                    input: Ok(input.arguments),
                    rejection: None,
                    key_context,
                    parent,
                    attempt_ordinal,
                    invocation_id: crate::durable_host::concurrent::InvocationIdSource::HostTask,
                },
                command_path,
                stdin,
                has_stdout,
                has_stderr,
                EntityCallMode::Synchronous,
                Some(activation),
                caller,
                Some(env_overlay),
            )
            .await
            .map_err(|error| {
                cleanup_failed_tool_dispatch(accessor, None, stdout_rep, stderr_rep, error)
            })?;
            let response = match dispatch {
                ToolCallDispatch::Rejected { response, stdin } => {
                    close_stdin(accessor, stdin)?;
                    reject_output(accessor, stdout)?;
                    reject_output(accessor, stderr)?;
                    *response
                }
                ToolCallDispatch::Accepted(mut accepted) => {
                    // A native body reads an attachment, not a durable input: the host pumps
                    // the durable stdin into one for it. A component body reads the durable
                    // stdin itself.
                    let native_body = matches!(
                        accepted.durability.scope().activation().source(),
                        golem_common::model::entity::EntityActivationSource::Host { .. }
                    );
                    accepted.stdin = match accepted.stdin.take() {
                        Some(ToolCallStdin::Durable(endpoint)) if native_body => {
                            let attachment = accessor.native_stdin(*endpoint).map_err(|error| {
                                cleanup_failed_tool_dispatch(
                                    accessor, None, stdout_rep, stderr_rep, error,
                                )
                            })?;
                            Some(ToolCallStdin::Attachment(attachment))
                        }
                        stdin => stdin,
                    };
                    let execution =
                        spawn_tool_execution(accessor, *accepted, stdout, stderr).await?;
                    let await_result = super::execution::await_tool_invoke_plans(
                        accessor,
                        vec![execution.get_plan()],
                    );
                    let requests = worker.cancel_requests().clone();
                    let owner = worker.owner_execution();
                    let forward_cancel = async {
                        let Some(scope) = execution.cancel_scope else {
                            return std::future::pending::<Result<(), WorkerExecutorError>>().await;
                        };
                        requests.requested(key.into()).await;
                        owner.request_entity_cancel(scope, requests.clone()).await
                    };
                    tokio::pin!(await_result);
                    let responses = tokio::select! {
                        result = &mut await_result => result?,
                        forwarded = forward_cancel => {
                            forwarded?;
                            await_result.await?
                        }
                    };
                    let [response]: [_; 1] =
                        responses.try_into().map_err(|responses: Vec<_>| {
                            anyhow::anyhow!(
                                "one tool execution returned {} results instead of one",
                                responses.len()
                            )
                        })?;
                    response
                }
            };
            Ok::<_, anyhow::Error>(response)
        };
        let drain = |drain: Option<(
            StreamSession,
            DurableStreamHandle,
            LiveStreamEndpoint,
            AttachmentStreamRelay,
        )>| async move {
            if let Some((streams, handle, endpoint, relay)) = drain {
                tokio::try_join!(relay.run(), async {
                    streams
                        .drain_registered_output(
                            handle,
                            endpoint,
                            Arc::new(SchemaGraph::empty()),
                            SchemaType::u8(),
                        )
                        .await
                        .map_err(SessionError::into_trap)
                })?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (response, (), ()) =
            tokio::try_join!(execute, drain(stdout_drain), drain(stderr_drain))
                .map_err(wasmtime::Error::from_anyhow)?;
        let response = admit_tool_response_secret_holds(
            accessor,
            response,
            crate::durable_host::concurrent::InvocationIdSource::HostTask,
            Some(parent_start_index),
        )
        .await
        .map_err(wasmtime::Error::from_anyhow)?;
        if let Some((prepared, streams)) = &session {
            let value = ToolInvocationOutput {
                outcome: response.clone(),
                stdout: prepared
                    .stream_mappings
                    .iter()
                    .find(|mapping| mapping.role == SessionStreamRole::ToolStdout)
                    .map(|mapping| {
                        SchemaValueStream::from_host_endpoint(
                            crate::durable_host::durable_session::RegisteredOutputStream {
                                transport_stream_id: mapping.transport_stream_id,
                                role: mapping.role,
                            },
                        )
                    }),
                stderr: prepared
                    .stream_mappings
                    .iter()
                    .find(|mapping| mapping.role == SessionStreamRole::ToolStderr)
                    .map(|mapping| {
                        SchemaValueStream::from_host_endpoint(
                            crate::durable_host::durable_session::RegisteredOutputStream {
                                transport_stream_id: mapping.transport_stream_id,
                                role: mapping.role,
                            },
                        )
                    }),
            }
            .into_typed_schema_value()
            .map_err(|error| wasmtime::Error::msg(error.to_string()))?;
            streams
                .materialize_result(
                    value.value().clone(),
                    value.graph(),
                    value.root_type(),
                    prepared.attempt.invocation.target_component_revision,
                )
                .await
                .map_err(|error| wasmtime::Error::from_anyhow(error.into_trap()))?;
        }
        result
            .send(response)
            .map_err(|_| wasmtime::Error::msg("native tool result receiver dropped"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::stream_bus::LiveStreamEventPayload;
    use crate::durable_host::tool::attachment::{AttachmentMemory, attachment_pair};
    use golem_common::model::durable_stream::{StreamError, StreamTerminal, StreamTerminalAuthor};
    use golem_schema::schema::SchemaValue;
    use test_r::test;

    #[test]
    #[test_r::timeout("5s")]
    async fn native_output_relay_cutoff_wakes_a_pending_attachment_read() {
        let (producer, consumer, _) = attachment_pair(8, AttachmentMemory::inert());
        producer.configure_live();
        let (publisher, endpoint) = accounted_relay_stream_pair(1, None).unwrap();
        let lifecycle = endpoint.lifecycle();
        let _primary = endpoint.activate();
        let relay = AttachmentStreamRelay {
            source: consumer.into_stream_producer(),
            publisher,
            lifecycle: lifecycle.clone(),
            runtime_source: None,
            runtime_teardown: Arc::new(|| false),
            interrupt: Box::pin(std::future::pending()),
            finished: false,
        };
        let mut run = Box::pin(relay.run());
        assert!(futures::poll!(&mut run).is_pending());
        let task = tokio::spawn(run);
        tokio::task::yield_now().await;
        lifecycle.source_cancellation().cancel();
        task.await.unwrap().unwrap();
        assert!(producer.write(vec![29]).await.is_err());
        assert!(!lifecycle.is_aborted());
    }

    #[test]
    #[test_r::timeout("5s")]
    async fn native_output_relay_replays_only_the_recorded_cutoff_prefix() {
        let (producer, consumer, _) = attachment_pair(8, AttachmentMemory::inert());
        producer.configure_live();
        producer.write(vec![17, 255, 39, 61, 83]).await.unwrap();
        let controller = producer.controller();
        let (publisher, endpoint) = accounted_relay_stream_pair(8, None).unwrap();
        let lifecycle = endpoint.lifecycle();
        lifecycle.configure_native_acceptance(3, Some(3));
        lifecycle.source_cancellation().cancel();
        let mut primary = endpoint.activate();
        AttachmentStreamRelay {
            source: consumer.into_stream_producer(),
            publisher,
            lifecycle: lifecycle.clone(),
            runtime_source: None,
            runtime_teardown: Arc::new(|| false),
            interrupt: Box::pin(std::future::pending()),
            finished: false,
        }
        .run()
        .await
        .unwrap();
        for (offset, byte) in [17, 255, 39].into_iter().enumerate() {
            let event = primary.recv().await.unwrap();
            assert_eq!(event.offset, offset as u64);
            assert_eq!(
                event.payload,
                LiveStreamEventPayload::Item(SchemaValue::U8(byte))
            );
        }
        assert!(futures::poll!(Box::pin(primary.recv())).is_pending());
        assert_eq!(controller.metadata().charged_bytes, 0);
        assert!(producer.write(vec![107]).await.is_err());
        assert!(!lifecycle.is_aborted());
    }

    #[test]
    #[test_r::timeout("5s")]
    async fn native_output_relay_retains_chunk_charge_and_publishes_typed_failure() {
        let (producer, consumer, _) = attachment_pair(8, AttachmentMemory::inert());
        producer.configure_live();
        producer.write(vec![17, 255, 39]).await.unwrap();
        producer.fail(ByteStreamFailure::Cancelled).unwrap();
        let controller = producer.controller();
        let (publisher, endpoint) = accounted_relay_stream_pair(1, None).unwrap();
        let lifecycle = endpoint.lifecycle();
        let mut primary = endpoint.activate();
        let relay = AttachmentStreamRelay {
            source: consumer.into_stream_producer(),
            publisher,
            lifecycle: lifecycle.clone(),
            runtime_source: None,
            runtime_teardown: Arc::new(|| false),
            interrupt: Box::pin(std::future::pending()),
            finished: false,
        };
        let run = relay.run();
        tokio::pin!(run);
        assert!(futures::poll!(&mut run).is_pending());
        assert_eq!(controller.metadata().buffered_bytes, 0);
        assert_eq!(controller.metadata().charged_bytes, 3);
        for (offset, byte) in [17, 255, 39].into_iter().enumerate() {
            let event = primary.recv().await.unwrap();
            assert_eq!(event.offset, offset as u64);
            assert_eq!(
                event.payload,
                LiveStreamEventPayload::Item(SchemaValue::U8(byte))
            );
            if offset < 2 {
                assert!(futures::poll!(&mut run).is_pending());
                assert_eq!(
                    controller.metadata().charged_bytes,
                    if offset == 0 { 3 } else { 0 }
                );
            }
        }
        run.await.unwrap();
        assert_eq!(controller.metadata().charged_bytes, 0);
        let event = primary.recv().await.unwrap();
        assert_eq!(event.offset, 3);
        assert_eq!(
            event.payload,
            LiveStreamEventPayload::Terminal {
                authored_by: StreamTerminalAuthor::Host,
                terminal: StreamTerminal::Failed(StreamError::Interrupted(
                    "tool output cancelled".into()
                )),
            }
        );
        assert!(!lifecycle.is_aborted());
    }

    #[test]
    #[test_r::timeout("5s")]
    async fn dropping_backpressured_native_output_relay_does_not_publish_a_terminal() {
        let (producer, consumer, _) = attachment_pair(8, AttachmentMemory::inert());
        producer.configure_live();
        producer.write(vec![17, 255, 39]).await.unwrap();
        let controller = producer.controller();
        let (publisher, endpoint) = accounted_relay_stream_pair(1, None).unwrap();
        let lifecycle = endpoint.lifecycle();
        let mut primary = endpoint.activate();
        let relay = AttachmentStreamRelay {
            source: consumer.into_stream_producer(),
            publisher,
            lifecycle: lifecycle.clone(),
            runtime_source: None,
            runtime_teardown: Arc::new(|| false),
            interrupt: Box::pin(std::future::pending()),
            finished: false,
        };
        let mut run = Box::pin(relay.run());
        assert!(futures::poll!(&mut run).is_pending());
        assert_eq!(controller.metadata().charged_bytes, 3);
        drop(run);
        assert_eq!(controller.metadata().charged_bytes, 0);
        assert!(lifecycle.is_aborted());
        let event = primary.recv().await.unwrap();
        assert_eq!(event.offset, 0);
        assert_eq!(
            event.payload,
            LiveStreamEventPayload::Item(SchemaValue::U8(17))
        );
        let read = primary.recv();
        tokio::pin!(read);
        assert!(futures::poll!(&mut read).is_pending());
    }
}

// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use crate::durable_host::authorization::targets::CanonicalGuestPath;
use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessPermissionCheck, CallReplayOutcome, DurableCallSession,
    InvocationIdSource, LeaveIncompleteOnDrop, NotCancellable, SharedDurableContext,
};
use crate::durable_host::durability::{
    DurabilityHost, ImportNumbering, NativeCustomInvocationScope,
};
use crate::durable_host::tool::attachment::{AttachmentController, AttachmentWriter};
use crate::durable_host::tool::durability::native_host_failure;
use crate::durable_host::tool::input::NativeAttachmentInput;
use crate::durable_host::{EffectRelease, filesystem_gone};
use crate::services::HasWorker;
use crate::services::agent_filesystem::{
    AccessError, Error as AgentFilesystemError, FilesystemGenerationHandle, OpenNode,
    WritePlacement,
};
use crate::wasi_filesystem::{
    AgentDescriptor, AgentOpenRequest, AgentOpenRouteError, agent_descriptor_guest_path,
    agent_path_target, filesystem_permission_targets, permission_check_request, route_agent_open,
};
use crate::worker::tasks::NativeReconstructionSpawner;
use crate::workerctx::WorkerCtx;
use async_trait::async_trait;
use golem_common::model::IdempotencyKey;
use golem_common::model::caller::Caller;
use golem_common::model::card::FilesystemVerb;
use golem_common::model::oplog::host_functions::{FilesystemPermissionCheck, HostFunctionName};
use golem_common::model::oplog::payload::types::{
    SerializableToolError, SerializableToolResultValue, SerializableToolRpcError,
    SerializableToolStructuredResult,
};
use golem_common::model::oplog::{DeniablePair, DurableFunctionType, HostPayloadPair};
use golem_common::model::tool::{CompiledToolBinding, HostToolId};
use golem_common::schema::{FromSchema, IntoSchema, IntoTypedSchemaValue, TypedSchemaValue};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use std::collections::BTreeMap;
use std::sync::Arc;

mod cancellation;

/// Native host access backed by the invocation's real context. Durable calls acquire only
/// synchronous context windows; owned continuations can progress while the handler awaits.
pub struct NativeToolContext<Ctx: WorkerCtx> {
    cancellation: Arc<cancellation::NativeCancellationScope<Ctx>>,
    pub(crate) shared: SharedDurableContext<Ctx>,
    tasks: NativeReconstructionSpawner,
}

pub use crate::durable_host::p3::http::native::NativeHttpResponse;

struct NativeCustomInvocation;

impl HostPayloadPair for NativeCustomInvocation {
    type Req = TypedSchemaValue;
    type Resp = TypedSchemaValue;

    const INTERFACE: &'static str = "golem::durability";
    const FUNCTION: &'static str = "native-custom-invocation";
    const FQFN: &'static str = "golem::durability::native-custom-invocation";
    const HOST_FUNCTION_NAME: HostFunctionName = HostFunctionName::Custom(String::new());
}

impl<Ctx: WorkerCtx> NativeToolContext<Ctx> {
    pub(crate) fn new(
        context: Ctx,
        registration: crate::worker::entity_slot::EntitySlotRegistration,
        tasks: NativeReconstructionSpawner,
    ) -> Self {
        let shared = SharedDurableContext::new(context, None, registration);
        Self {
            cancellation: Arc::new(cancellation::NativeCancellationScope::new(
                shared.clone(),
                tasks.clone(),
            )),
            shared,
            tasks,
        }
    }

    pub fn cancellation(&self) -> golem_native_tool::NativeToolCancellation {
        self.cancellation.handle()
    }

    pub fn close_cancellation(&self) {
        self.cancellation.close();
    }

    pub fn is_live(&self) -> bool {
        self.shared.with_ctx(|ctx| ctx.is_live())
    }

    /// Spawns a continuation owned by this invocation, for the HTTP and filesystem adapters.
    /// `task` gets its own handle to the invocation's context only inside the spawned future,
    /// after the spawner admitted it, and the invocation drains that future before it finishes.
    /// Crate-internal on purpose: a handler that held an owned handle past its call would keep
    /// the entity registered and the owner from idle eviction.
    pub(crate) fn spawn_owned<F>(
        &self,
        task: impl FnOnce(Self) -> F + Send + 'static,
    ) -> Result<(), WorkerExecutorError>
    where
        F: Future<Output = Result<(), WorkerExecutorError>> + Send + 'static,
    {
        let context = Self {
            shared: self.shared.clone(),
            tasks: self.tasks.clone(),
            cancellation: self.cancellation.clone(),
        };
        self.tasks.spawn(async move { task(context).await })
    }

    pub async fn get_environment(&mut self) -> anyhow::Result<Vec<(String, String)>> {
        self.shared.get_durable_environment().await
    }

    /// Sends a buffered request through the guest HTTP durability, retry and body recovery protocol.
    /// The response body and trailers are consumed before this call returns. A body longer than
    /// `max_body_bytes` stops the read at the chunk that crosses the limit, finalizes the body as
    /// a dropped guest stream does, and returns `HttpResponseBodySize`. HTTP errors are inner
    /// errors; an outer error traps the invocation and preserves incomplete-call repair.
    pub async fn send_http(
        &self,
        request: http::Request<bytes::Bytes>,
        options: Option<wasmtime_wasi_http::RequestOptions>,
        max_body_bytes: usize,
    ) -> anyhow::Result<
        Result<NativeHttpResponse, wasmtime_wasi_http::p3::bindings::http::types::ErrorCode>,
    > {
        crate::durable_host::p3::http::native::send(self, request, options, max_body_bytes).await
    }

    /// Runs a registered durable host call with a direct return to the native handler.
    /// A recorded result bypasses `effect`. An incomplete call that can be repaired uses
    /// the same key as the first attempt. The key only deduplicates a remote effect if the
    /// peer honors it. The closure receives the agent authority captured at admission or repair,
    /// and must enforce any operation-specific permissions before performing the effect.
    pub async fn durable_call<Pair: HostPayloadPair>(
        &mut self,
        request: Pair::Req,
        function_type: DurableFunctionType,
        effect: impl AsyncFnOnce(AuthCtx, IdempotencyKey) -> anyhow::Result<Pair::Resp>,
    ) -> anyhow::Result<Pair::Resp> {
        let call =
            DurableCallSession::<Pair, LeaveIncompleteOnDrop>::start_context_with_agent_authority(
                &self.shared,
                |ctx| ctx.durable_ctx_mut(),
                request,
                function_type,
            )
            .await?;
        self.run_durable_call(call, effect).await
    }

    /// Runs a custom effect with the same schema-typed request and result payloads as the guest SDK.
    /// The inner result is recorded; the outer error interrupts the call without recording a result.
    /// Completed calls do not execute the closure. An incomplete call may execute it again with
    /// the original key; the external service must honor that key to deduplicate the effect.
    pub async fn custom_durable_call<Input, Output, Error>(
        &mut self,
        function_name: impl Into<String>,
        function_type: DurableFunctionType,
        input: &Input,
        effect: impl AsyncFnOnce(
            &mut Self,
            AuthCtx,
            IdempotencyKey,
        ) -> anyhow::Result<Result<Output, Error>>,
    ) -> anyhow::Result<Result<Output, Error>>
    where
        Input: IntoSchema,
        Output: IntoSchema + FromSchema,
        Error: IntoSchema + FromSchema,
    {
        let request = input.into_typed_schema_value()?;
        let parent = self.shared.current_custom_scope();
        let invocation_id =
            self.shared
                .with_ctx(|ctx| match ctx.guest_import_numbering(parent) {
                    ImportNumbering::Under {
                        root,
                        anchor,
                        ordinals,
                    } => Ok(Some(ordinals.next_id(root, anchor))),
                    ImportNumbering::Unidentified(_) => {
                        anyhow::bail!("custom durability requires an active invocation")
                    }
                })?;
        // The custom call is a replayable owner, not an observation of its parent's body.
        let mut access = self.shared.with_custom_scope(None);
        let mut call = DurableCallSession::<NativeCustomInvocation, LeaveIncompleteOnDrop>::start_context_with_authority_options(
            &access,
            |ctx| ctx.durable_ctx_mut(),
            request,
            function_type,
            AccessClaimOptions {
                custom_function_name: Some(function_name.into()),
                parent_start_index: parent.map(|scope| scope.owner_start_index),
                invocation_id: InvocationIdSource::Reserved(invocation_id),
                incomplete_repair_authorized_by_scope: true,
                ..Default::default()
            },
        )
        .await?;
        let key = self.shared.with_ctx(|ctx| {
            if parent.is_some() {
                ctx.idempotency_key_position(None)
                    .derive(call.start_index())
            } else {
                ctx.derive_idempotency_key(call.start_index())
            }
        });
        if !call.is_live() {
            match call.replay_context(&mut access).await? {
                CallReplayOutcome::Replayed(response) => {
                    return Ok(Result::<Output, Error>::from_value(response.value())?);
                }
                CallReplayOutcome::Incomplete(repair) => call = repair,
            }
        }
        let scope = NativeCustomInvocationScope::open(&self.shared, call.start_index())?;
        let mut body = Self {
            shared: scope.context(),
            tasks: self.tasks.clone(),
            cancellation: self.cancellation.clone(),
        };
        let response = match effect(&mut body, call.take_agent_auth_ctx(), key).await {
            Ok(response) => response.into_typed_schema_value()?,
            Err(error) => return Err(call.trap(error)),
        };
        scope.require_children_finished()?;
        let response = call.complete(&mut access, response).await?;
        Ok(Result::<Output, Error>::from_value(response.value())?)
    }

    async fn run_durable_call<Pair: HostPayloadPair>(
        &mut self,
        mut call: DurableCallSession<Pair, LeaveIncompleteOnDrop>,
        effect: impl AsyncFnOnce(AuthCtx, IdempotencyKey) -> anyhow::Result<Pair::Resp>,
    ) -> anyhow::Result<Pair::Resp> {
        let custom_scope = self.shared.current_custom_scope();
        let key = self.shared.with_ctx(|ctx| match custom_scope {
            Some(_) => ctx
                .idempotency_key_position(None)
                .derive(call.start_index()),
            None => ctx.derive_idempotency_key(call.start_index()),
        });
        if !call.is_live() {
            match call.replay_context(&mut self.shared).await? {
                CallReplayOutcome::Replayed(response) => return Ok(response),
                CallReplayOutcome::Incomplete(repair) => call = repair,
            }
        }
        let response = match effect(call.take_agent_auth_ctx(), key).await {
            Ok(response) => response,
            Err(error) => return Err(call.trap(error)),
        };
        call.complete(&mut self.shared, response)
            .await
            .map_err(|error| error.into_marked_anyhow())
    }

    /// Opens a file relative to the owner's preopen using the WASI open policy.
    pub async fn open_file(
        &self,
        path: &str,
        options: NativeFileOptions,
    ) -> anyhow::Result<NativeFile<'_, Ctx>> {
        let (preopen, guest_path) = self.shared.with_ctx(|ctx| {
            if !ctx.has_filesystem() {
                return Err(WorkerExecutorError::permission_denied(
                    "tool has no filesystem access",
                )
                .into());
            }
            let preopen = ctx.filesystem_preopen();
            let guest_path = agent_descriptor_guest_path(&preopen, path)?;
            Ok::<_, anyhow::Error>((preopen, guest_path))
        })?;
        let open = AgentOpenRequest {
            read: options.read,
            write: options.write,
            create: options.create,
            exclusive: options.exclusive,
            truncate: options.truncate,
            follow: options.follow_symlinks,
            directory: false,
            mutate_directory: false,
            unsupported_sync: false,
        };
        let target = agent_path_target(&preopen, path)
            .ok_or_else(|| anyhow::anyhow!("sandbox preopen is not a directory"))?;
        let node = self
            .ordered_filesystem_effect(
                open.permissions(guest_path.clone()),
                move |generation| async move {
                    // An admitted open must finish before the owner releases filesystem order.
                    let opened = route_agent_open(
                        &generation,
                        target,
                        open,
                        Box::pin(std::future::pending()),
                    )
                    .await
                    .map_err(|error| match error {
                        AgentOpenRouteError::Invalid => anyhow::anyhow!("invalid sandbox open"),
                        AgentOpenRouteError::Unsupported => {
                            anyhow::anyhow!("unsupported sandbox open")
                        }
                        AgentOpenRouteError::SymlinkLoop => {
                            anyhow::anyhow!("sandbox open encountered a symlink loop")
                        }
                        AgentOpenRouteError::Interrupted(kind) => {
                            WorkerExecutorError::Interrupted { kind }.into()
                        }
                        AgentOpenRouteError::Filesystem(AgentFilesystemError::Access(
                            AccessError::Revoked,
                        )) => filesystem_gone().into(),
                        AgentOpenRouteError::Filesystem(error) => error.into(),
                    })?;
                    Ok(opened.node)
                },
            )
            .await?;
        anyhow::ensure!(
            matches!(node, OpenNode::File(_)),
            "sandbox path is not a file"
        );
        Ok(NativeFile {
            context: Self {
                shared: self.shared.clone(),
                tasks: self.tasks.clone(),
                cancellation: self.cancellation.clone(),
            },
            path: guest_path,
            descriptor: AgentDescriptor::new(node, preopen.path().join(path)),
            _owner: std::marker::PhantomData,
        })
    }

    async fn ordered_filesystem_effect<T, F>(
        &self,
        requests: Vec<(FilesystemVerb, CanonicalGuestPath)>,
        effect: impl FnOnce(FilesystemGenerationHandle) -> F,
    ) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        self.ordered_filesystem_stream(requests, effect)
            .await
            .map(|(value, _)| value)
    }

    async fn ordered_filesystem_stream<T, F>(
        &self,
        requests: Vec<(FilesystemVerb, CanonicalGuestPath)>,
        effect: impl FnOnce(FilesystemGenerationHandle) -> F,
    ) -> anyhow::Result<(T, crate::wasi_filesystem::p3::StreamOrder)>
    where
        T: Send + 'static,
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let request = permission_check_request(&requests);
        let targets = self
            .shared
            .with_ctx(|ctx| filesystem_permission_targets(ctx, &requests));
        let (check, decision) =
            AccessPermissionCheck::new(targets.map_err(|error| error.to_string()));
        let access = self.shared.p3();
        let call = DurableCallSession::<FilesystemPermissionCheck, NotCancellable>::start_context_with_options(
            &access,
            crate::durable_host::p3::durable_worker_ctx::<Ctx, Ctx>,
            DurableFunctionType::ReadLocal,
            AccessClaimOptions { permission_check: Some(check), ..Default::default() },
            async |_| Ok(request.clone()),
        )
        .await?;
        let denied = match decision.await? {
            Some(Err(denial)) => Some(FilesystemPermissionCheck::denied(&request, &denial)),
            _ => None,
        };
        let (outcome, mut delivery) = crate::wasi_filesystem::p3::finish_ordered_stream(
            &access,
            call,
            denied,
            EffectRelease::InStoreHoldingCall,
            || {
                let generation = self
                    .shared
                    .with_ctx(|ctx| ctx.filesystem_generation_handle());
                let effect = effect(generation);
                Ok(async move {
                    effect.await.map_err(|error| {
                        wasmtime_wasi::p3::filesystem::FilesystemError::trap(
                            wasmtime::Error::from_anyhow(error),
                        )
                    })
                })
            },
        )
        .await
        .map_err(native_filesystem_error)?;
        delivery.prepare_host_delivery(None).await?;
        delivery.delivered();
        outcome.map_err(native_filesystem_error)
    }

    pub async fn get_config_value(
        &mut self,
        path: Vec<String>,
        expected: golem_schema::schema::wit::wire::SchemaGraph,
    ) -> anyhow::Result<
        Result<
            golem_schema::schema::wit::wire::SchemaValueTree,
            crate::preview2::golem::agent::host::ConfigValueError,
        >,
    > {
        self.shared.get_config_value(path, expected).await
    }
}

/// Open flags for a file in the invocation owner's sandbox.
#[derive(Default)]
pub struct NativeFileOptions {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub exclusive: bool,
    pub truncate: bool,
    pub follow_symlinks: bool,
}

/// An open sandbox file, scoped to the native invocation that opened it.
pub struct NativeFile<'a, Ctx: WorkerCtx> {
    context: NativeToolContext<Ctx>,
    path: CanonicalGuestPath,
    descriptor: AgentDescriptor,
    _owner: std::marker::PhantomData<&'a NativeToolContext<Ctx>>,
}

impl<Ctx: WorkerCtx> NativeFile<'_, Ctx> {
    /// Reads through the same cursor, generation and effect/delivery order as WASI P3.
    pub async fn read_via_stream(&self, offset: u64) -> anyhow::Result<NativeFileReader<'_, Ctx>> {
        let mut cursor =
            crate::wasi_filesystem::p3::FileReadCursor::new(self.descriptor.clone(), offset);
        let interrupt = self
            .context
            .shared
            .with_ctx(|ctx| ctx.create_interrupt_signal());
        let ((cursor, buffered), order) = self
            .context
            .ordered_filesystem_stream(
                vec![(FilesystemVerb::Read, self.path.clone())],
                move |generation| async move {
                    let first = cursor
                        .read(
                            &generation,
                            crate::wasi_filesystem::p3::FILESYSTEM_READ_CHUNK_SIZE,
                            interrupt,
                        )
                        .map_err(native_filesystem_error)?
                        .await
                        .map_err(native_filesystem_error)?;
                    cursor
                        .advance(first.len())
                        .map_err(native_filesystem_error)?;
                    Ok((cursor, first))
                },
            )
            .await?;
        if buffered.is_empty() {
            return Ok(NativeFileReader {
                producer: crate::wasi_filesystem::p3::FilesystemReadProducer::empty(),
                result: None,
                _file: std::marker::PhantomData,
            });
        }
        let (demands, demands_rx) = tokio::sync::mpsc::channel(1);
        let (result_tx, result) = tokio::sync::oneshot::channel();
        let access = self.context.shared.p3();
        let (activity, attribution) = self.context.shared.with_ctx(|ctx| {
            (
                ctx.tail_work_tracker().activity(),
                ctx.attribution.capture(),
            )
        });
        let task = crate::wasi_filesystem::p3::FilesystemReadTask::<Ctx>::new(
            demands_rx, cursor, order, result_tx, activity,
        );
        self.context.spawn_owned(|_| async move {
            attribution
                .run(task.run(&access))
                .await
                .map_err(|error| WorkerExecutorError::from(anyhow::Error::from(error)))
        })?;
        Ok(NativeFileReader {
            producer: crate::wasi_filesystem::p3::FilesystemReadProducer::new(buffered, demands),
            result: Some(result),
            _file: std::marker::PhantomData,
        })
    }

    /// Opens an ordered WASI filesystem writer. `None` appends; `Some` writes at an offset.
    pub async fn write_via_stream(
        &self,
        offset: Option<u64>,
    ) -> anyhow::Result<NativeFileWriter<'_, Ctx>> {
        let (permit, order) = match offset {
            Some(_) => crate::wasi_filesystem::p3::admit_native_stream_write::<golem_common::model::oplog::host_functions::P3FilesystemTypesDescriptorWriteViaStream, Ctx>(&self.context.shared, &self.descriptor, self.path.clone()).await?,
            None => crate::wasi_filesystem::p3::admit_native_stream_write::<golem_common::model::oplog::host_functions::P3FilesystemTypesDescriptorAppendViaStream, Ctx>(&self.context.shared, &self.descriptor, self.path.clone()).await?,
        };
        let (chunks, chunks_rx) = tokio::sync::mpsc::unbounded_channel();
        let (result_tx, result) = tokio::sync::oneshot::channel();
        let access = self.context.shared.p3();
        let (activity, attribution) = self.context.shared.with_ctx(|ctx| {
            (
                ctx.tail_work_tracker().activity(),
                ctx.attribution.capture(),
            )
        });
        let task = crate::wasi_filesystem::p3::FilesystemWriteTask::<Ctx>::new(
            chunks_rx,
            result_tx,
            self.descriptor.clone(),
            offset.map_or(WritePlacement::Append, WritePlacement::At),
            activity,
            order,
            permit,
        );
        self.context.spawn_owned(|_| async move {
            attribution
                .run(task.run(&access))
                .await
                .map_err(|error| WorkerExecutorError::from(anyhow::Error::from(error)))
        })?;
        Ok(NativeFileWriter {
            consumer: crate::wasi_filesystem::p3::FilesystemWriteConsumer::new(chunks),
            result,
            _file: std::marker::PhantomData,
        })
    }

    pub async fn read_at(&mut self, offset: u64, length: usize) -> anyhow::Result<bytes::Bytes> {
        self.read_via_stream(offset).await?.read(length).await
    }

    pub async fn write_at(&mut self, offset: u64, bytes: bytes::Bytes) -> anyhow::Result<u64> {
        let mut writer = self.write_via_stream(Some(offset)).await?;
        let written = writer.write(bytes).await?;
        writer.finish().await?;
        Ok(written as u64)
    }
}

fn native_filesystem_error(error: wasmtime_wasi::p3::filesystem::FilesystemError) -> anyhow::Error {
    match error.downcast() {
        Ok(code) => anyhow::Error::new(code),
        Err(error) => error.into(),
    }
}

/// A demand-driven sandbox reader. It cannot outlive the invocation's descriptor.
pub struct NativeFileReader<'a, Ctx: WorkerCtx> {
    producer: crate::wasi_filesystem::p3::FilesystemReadProducer,
    result:
        Option<tokio::sync::oneshot::Receiver<crate::wasi_filesystem::p3::FilesystemReadResult>>,
    _file: std::marker::PhantomData<&'a NativeFile<'a, Ctx>>,
}

impl<Ctx: WorkerCtx> NativeFileReader<'_, Ctx> {
    pub async fn read(&mut self, length: usize) -> anyhow::Result<bytes::Bytes> {
        let bytes = self.producer.read_native(length).await?;
        if bytes.is_empty()
            && length > 0
            && let Some(result) = &mut self.result
        {
            let outcome = result.await;
            self.result = None;
            outcome??.map_err(anyhow::Error::new)?;
        }
        Ok(bytes)
    }
}

/// A sandbox writer with the guest stream's per-chunk effects and acknowledgements.
pub struct NativeFileWriter<'a, Ctx: WorkerCtx> {
    consumer: crate::wasi_filesystem::p3::FilesystemWriteConsumer,
    result: tokio::sync::oneshot::Receiver<
        wasmtime::Result<Result<(), wasmtime_wasi::p3::bindings::filesystem::types::ErrorCode>>,
    >,
    _file: std::marker::PhantomData<&'a NativeFile<'a, Ctx>>,
}

impl<Ctx: WorkerCtx> NativeFileWriter<'_, Ctx> {
    pub async fn write(&mut self, bytes: bytes::Bytes) -> anyhow::Result<usize> {
        self.consumer.write_native(bytes).await.map_err(Into::into)
    }

    pub async fn finish(mut self) -> anyhow::Result<()> {
        self.consumer.finish_native().await?;
        self.result.await??.map_err(anyhow::Error::new)?;
        Ok(())
    }
}

/// The exact, deployment-pinned identity of a native implementation.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NativeToolKey {
    pub host_tool_id: HostToolId,
    pub implementation_version: String,
}

/// Invocation data generated by the native authoring macro and passed to its handler.
pub struct NativeToolInvocation {
    pub command_path: Vec<String>,
    pub input: TypedSchemaValue,
    pub caller: Caller,
    pub cancellation: golem_native_tool::NativeToolCancellation,
    pub stdin: Option<NativeToolStdin>,
    pub stdout: Option<NativeToolOutput>,
    pub stderr: Option<NativeToolOutput>,
}

/// Safe native view of a tool input attachment.
pub struct NativeToolStdin {
    pub(crate) input: NativeAttachmentInput,
    pub(crate) controller: AttachmentController,
    pub(crate) tasks: NativeReconstructionSpawner,
}

impl NativeToolStdin {
    pub async fn read<Ctx: WorkerCtx>(
        &mut self,
        context: &mut NativeToolContext<Ctx>,
    ) -> Option<Result<Vec<u8>, String>> {
        match self.input.read(&mut context.shared).await {
            Ok(item) => item.map(|item| item.map_err(|error| format!("{error:?}"))),
            Err(error) => {
                native_attachment_failure(&context.shared, &self.controller, &self.tasks, error)
                    .await
            }
        }
    }
}

/// Safe native view of a tool output attachment.
#[derive(Clone)]
pub struct NativeToolOutput {
    pub(crate) writer: AttachmentWriter,
    pub(crate) tasks: NativeReconstructionSpawner,
}

impl NativeToolOutput {
    pub async fn write<Ctx: WorkerCtx>(
        &self,
        context: &mut NativeToolContext<Ctx>,
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        let result = crate::durable_host::tool::durability::write_native(
            &mut context.shared,
            self.writer.clone(),
            &self.tasks,
            bytes,
        )
        .await;
        match result {
            Ok(result) => result.map_err(|error| format!("{error:?}")),
            Err(error) => {
                native_attachment_failure(
                    &context.shared,
                    &self.writer.controller(),
                    &self.tasks,
                    error,
                )
                .await
            }
        }
    }

    pub async fn finish<Ctx: WorkerCtx>(
        &self,
        context: &mut NativeToolContext<Ctx>,
    ) -> Result<(), String> {
        let result = crate::durable_host::tool::durability::finish_native(
            &mut context.shared,
            self.writer.clone(),
        )
        .await;
        match result {
            Ok(result) => result.map_err(|error| format!("{error:?}")),
            Err(error) => {
                native_attachment_failure(
                    &context.shared,
                    &self.writer.controller(),
                    &self.tasks,
                    error,
                )
                .await
            }
        }
    }
}

async fn native_attachment_failure<Ctx: WorkerCtx>(
    context: &SharedDurableContext<Ctx>,
    controller: &AttachmentController,
    tasks: &NativeReconstructionSpawner,
    error: anyhow::Error,
) -> ! {
    let admission_rejected = error.chain().any(|cause| {
        cause
            .downcast_ref::<WorkerExecutorError>()
            .is_some_and(crate::durable_host::is_tool_attachment_live_admission_rejection)
    });
    if !admission_rejected {
        controller.fence_owner();
    }
    let failure = context.with_ctx(|ctx| native_host_failure(ctx, error));
    // Infrastructure failures belong to the body supervisor, never to a catchable SDK string.
    // Ordinary admission rejection leaves attachments available for terminal publication.
    let _ = tasks.report_body_failure(failure);
    std::future::pending().await
}

pub type NativeToolResult = Result<SerializableToolStructuredResult, SerializableToolRpcError>;

/// Executor-side contract generated for a native tool implementation.
///
/// Implementations call the same host functions through the facade that component imports call. Therefore
/// durable effects, policy checks, and panic behavior are shared with executor host functions.
#[async_trait]
pub trait NativeToolHandler<Ctx: WorkerCtx>: Send + Sync + 'static {
    async fn invoke(
        &self,
        ctx: &mut NativeToolContext<Ctx>,
        invocation: NativeToolInvocation,
    ) -> Result<NativeToolResult, WorkerExecutorError>;
}

/// Connects a typed macro-generated invoker to the executor's durable tool operation.
pub struct NativeToolAdapter<T>(pub T);

impl<Ctx: WorkerCtx> golem_native_tool::NativeToolStdinHandle<NativeToolContext<Ctx>>
    for NativeToolStdin
{
    fn read<'a>(
        &'a mut self,
        context: &'a mut NativeToolContext<Ctx>,
    ) -> golem_native_tool::NativeToolReadFuture<'a> {
        Box::pin(NativeToolStdin::read(self, context))
    }
}

impl<Ctx: WorkerCtx> golem_native_tool::NativeToolOutputHandle<NativeToolContext<Ctx>>
    for NativeToolOutput
{
    fn write<'a>(
        &'a mut self,
        context: &'a mut NativeToolContext<Ctx>,
        bytes: Vec<u8>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(NativeToolOutput::write(self, context, bytes))
    }

    fn finish<'a>(
        &'a mut self,
        context: &'a mut NativeToolContext<Ctx>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(NativeToolOutput::finish(self, context))
    }
}

#[async_trait]
impl<Ctx, T> NativeToolHandler<Ctx> for NativeToolAdapter<T>
where
    Ctx: WorkerCtx,
    T: golem_native_tool::NativeToolInvoker<NativeToolContext<Ctx>, anyhow::Error>,
{
    async fn invoke(
        &self,
        ctx: &mut NativeToolContext<Ctx>,
        invocation: NativeToolInvocation,
    ) -> Result<NativeToolResult, WorkerExecutorError> {
        let result = self
            .0
            .invoke(
                ctx,
                golem_native_tool::NativeToolInvocation {
                    command_path: invocation.command_path,
                    input: invocation.input,
                    caller: invocation.caller,
                    cancellation: invocation.cancellation,
                    stdin: invocation.stdin.map(|input| Box::new(input) as _),
                    stdout: invocation.stdout.map(|output| Box::new(output) as _),
                    stderr: invocation.stderr.map(|output| Box::new(output) as _),
                },
            )
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return Err(ctx
                    .shared
                    .with_ctx(|ctx| native_host_failure(ctx, error))
                    .await);
            }
        };
        Ok(match result {
            Ok(value) => Ok(SerializableToolStructuredResult {
                result: value
                    .result
                    .as_ref()
                    .map(SerializableToolResultValue::from_typed)
                    .transpose()
                    .map_err(WorkerExecutorError::runtime)?,
            }),
            Err(error) => {
                use golem_native_tool::NativeToolRpcError;
                let error = match error {
                    NativeToolRpcError::Cancelled => {
                        return Ok(Err(SerializableToolRpcError::Cancelled));
                    }
                    NativeToolRpcError::InvalidCommandPath(path) => {
                        SerializableToolError::InvalidCommandPath(path)
                    }
                    NativeToolRpcError::InvalidInput(details) => {
                        SerializableToolError::InvalidInput(details)
                    }
                    NativeToolRpcError::InvalidResult(details) => {
                        SerializableToolError::InvalidResult(details)
                    }
                    NativeToolRpcError::Custom { name, payload } => {
                        SerializableToolError::CustomError(Box::new(
                            golem_common::model::oplog::payload::types::SerializableCustomToolError {
                                name,
                                payload,
                            },
                        ))
                    }
                };
                Err(SerializableToolRpcError::RemoteToolError(Box::new(error)))
            }
        })
    }
}

pub struct NativeToolRegistration<Ctx: WorkerCtx> {
    pub definition: golem_native_tool::NativeToolDefinition,
    pub handler: Arc<dyn NativeToolHandler<Ctx>>,
}

impl<Ctx: WorkerCtx> Clone for NativeToolRegistration<Ctx> {
    fn clone(&self) -> Self {
        Self {
            definition: self.definition.clone(),
            handler: self.handler.clone(),
        }
    }
}

/// Immutable catalog. Construction rejects ambiguous exact identities before workers start.
pub struct NativeToolCatalog<Ctx: WorkerCtx> {
    registrations: BTreeMap<NativeToolKey, NativeToolRegistration<Ctx>>,
}

impl<Ctx: WorkerCtx> NativeToolCatalog<Ctx> {
    pub fn new(
        registrations: impl IntoIterator<Item = NativeToolRegistration<Ctx>>,
    ) -> Result<Self, String> {
        let mut entries = BTreeMap::new();
        for registration in registrations {
            registration.definition.validate()?;
            if registration.definition.id
                == golem_common::model::mcp_import::MCP_IMPORT_BRIDGE_HOST_TOOL_ID
            {
                return Err("mcp-import is reserved for the dynamic MCP bridge".into());
            }
            let key = NativeToolKey {
                host_tool_id: HostToolId::try_from(registration.definition.id.clone())?,
                implementation_version: registration.definition.implementation_version.clone(),
            };
            if entries.insert(key.clone(), registration).is_some() {
                return Err(format!(
                    "duplicate native tool implementation '{:?}@{}'",
                    key.host_tool_id, key.implementation_version
                ));
            }
        }
        Ok(Self {
            registrations: entries,
        })
    }

    pub fn empty() -> Self {
        Self {
            registrations: BTreeMap::new(),
        }
    }

    pub fn get(&self, key: &NativeToolKey) -> Option<NativeToolRegistration<Ctx>> {
        self.registrations.get(key).cloned()
    }
}

impl<Ctx: WorkerCtx> NativeToolRegistration<Ctx> {
    pub fn validate_dispatch(&self, binding: &CompiledToolBinding) -> Result<(), String> {
        let source_matches = matches!(
            &binding.source,
            golem_common::model::tool::ToolSource::Host { host_tool_id, implementation_version }
                if host_tool_id.as_str() == self.definition.id
                    && implementation_version == &self.definition.implementation_version
        );
        let digest_matches =
            binding.metadata_digest.as_blake3_hash().as_bytes() == &self.definition.metadata_digest;
        if !source_matches
            || binding.metadata_version != self.definition.metadata_version
            || !digest_matches
            || binding.version != self.definition.tool.version
        {
            return Err(format!(
                "native tool '{}@{}' does not match the deployment metadata identity",
                self.definition.id, self.definition.implementation_version
            ));
        }
        Ok(())
    }
}

/// Native implementations compiled into the production executor binary.
pub fn compiled_native_tools<Ctx: WorkerCtx>() -> Vec<NativeToolRegistration<Ctx>> {
    if golem_native_tool::conformance_fixture::enabled() {
        vec![NativeToolRegistration {
            definition: golem_native_tool::conformance_fixture::definition(),
            handler: Arc::new(NativeToolAdapter(
                golem_native_tool::conformance_fixture::ConformanceNativeTool,
            )),
        }]
    } else {
        Vec::new()
    }
}

impl<Ctx: WorkerCtx> Default for NativeToolCatalog<Ctx> {
    fn default() -> Self {
        Self::new(compiled_native_tools()).expect("compiled native tool inventory is invalid")
    }
}

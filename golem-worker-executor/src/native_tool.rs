// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

use crate::durable_host::concurrent::{
    AccessClaimOptions, AccessPermissionCheck, CallReplayOutcome, DurableCallSession,
    LeaveIncompleteOnDrop, NotCancellable, SharedDurableContext,
};
use crate::durable_host::tool::attachment::{AttachmentController, AttachmentWriter};
use crate::durable_host::tool::durability::native_host_failure;
use crate::durable_host::tool::input::NativeAttachmentInput;
use crate::durable_host::{EffectHistory, EffectRelease};
use crate::services::agent_filesystem::{
    self as fs, AccessMode, FileDisposition, FilesystemGenerationHandle, Follow, ObjectKind,
    OpenNode, OpenOptions, PathTarget, ReadRange, WritePlacement,
};
use crate::wasi_filesystem::{
    agent_descriptor_guest_path, filesystem_permission_targets, permission_check_request,
    run_agent_filesystem_call,
};
use crate::worker::tasks::NativeReconstructionSpawner;
use crate::workerctx::WorkerCtx;
use async_trait::async_trait;
use golem_common::model::IdempotencyKey;
use golem_common::model::caller::Caller;
use golem_common::model::card::FilesystemVerb;
use golem_common::model::entity::FilesystemCapability;
use golem_common::model::oplog::host_functions::FilesystemPermissionCheck;
use golem_common::model::oplog::payload::types::{
    SerializableToolError, SerializableToolResultValue, SerializableToolRpcError,
    SerializableToolStructuredResult,
};
use golem_common::model::oplog::{
    DeniablePair, DurableFunctionType, HostPayloadPair, HostResponsePermissionCheck,
};
use golem_common::model::tool::{CompiledToolBinding, HostToolId};
use golem_common::schema::TypedSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Native host access backed by the invocation's real context. Durable calls acquire only
/// synchronous context windows; owned continuations can progress while the handler awaits.
pub struct NativeToolContext<Ctx: WorkerCtx> {
    pub(crate) shared: SharedDurableContext<Ctx>,
}

impl<Ctx: WorkerCtx> NativeToolContext<Ctx> {
    pub(crate) fn new(
        context: Ctx,
        registration: crate::worker::entity_slot::EntitySlotRegistration,
    ) -> Self {
        Self {
            shared: SharedDurableContext::new(context, None, registration),
        }
    }

    pub fn is_live(&self) -> bool {
        self.shared.with_ctx(|ctx| ctx.is_live())
    }

    pub async fn get_environment(&mut self) -> anyhow::Result<Vec<(String, String)>> {
        self.shared.get_durable_environment().await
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
        let mut call =
            DurableCallSession::<Pair, LeaveIncompleteOnDrop>::start_context_with_agent_authority(
                &self.shared,
                |ctx| ctx.durable_ctx_mut(),
                request,
                function_type,
            )
            .await?;
        let key = self
            .shared
            .with_ctx(|ctx| ctx.derive_idempotency_key(call.start_index()));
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

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn test_bodyless_http_head(&mut self, uri: http::Uri) -> anyhow::Result<u16> {
        crate::durable_host::p3::http::native_head_test_support::head(&mut self.shared, uri).await
    }

    /// Creates a file at a path relative to the owner's sandbox preopen and writes its
    /// contents. An existing file is not replaced. Returns the number of bytes written.
    pub async fn create_file(&mut self, path: &str, bytes: bytes::Bytes) -> anyhow::Result<u64> {
        self.with_sandbox_file(
            path,
            FilesystemVerb::Write,
            OpenOptions::File {
                access: AccessMode::Write,
                disposition: FileDisposition::CreateExclusive,
                follow: Follow::No,
            },
            move |generation, file| async move {
                Ok(run_agent_filesystem_call(fs::write(
                    &generation,
                    &file,
                    WritePlacement::At(0),
                    bytes,
                ))
                .await?
                .written)
            },
        )
        .await
    }

    /// Reads a bounded range of a file at a path relative to the owner's sandbox preopen.
    pub async fn read_file(
        &mut self,
        path: &str,
        offset: u64,
        length: usize,
    ) -> anyhow::Result<bytes::Bytes> {
        self.with_sandbox_file(
            path,
            FilesystemVerb::Read,
            OpenOptions::Existing {
                expected: ObjectKind::File,
                access: AccessMode::Read,
                follow: Follow::No,
            },
            move |generation, file| async move {
                Ok(run_agent_filesystem_call(fs::read_file(
                    &generation,
                    &file,
                    ReadRange { offset, length },
                ))
                .await?)
            },
        )
        .await
    }

    async fn with_sandbox_file<T, F>(
        &mut self,
        path: &str,
        verb: FilesystemVerb,
        options: OpenOptions,
        effect: impl FnOnce(FilesystemGenerationHandle, fs::File) -> F + Send + 'static,
    ) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let (preopen, guest_path) = self.shared.with_ctx(|ctx| {
            if ctx.filesystem_capability() != FilesystemCapability::Capable {
                return Err(WorkerExecutorError::permission_denied(
                    "tool has no filesystem access",
                )
                .into());
            }
            let preopen = ctx.filesystem_preopen();
            let guest_path = agent_descriptor_guest_path(&preopen, path)?;
            Ok::<_, anyhow::Error>((preopen, guest_path))
        })?;
        let function_type = if matches!(verb, FilesystemVerb::Write) {
            DurableFunctionType::WriteLocal
        } else {
            DurableFunctionType::ReadLocal
        };
        let requests = [(verb, guest_path)];
        let request = permission_check_request(&requests);
        let targets = self
            .shared
            .with_ctx(|ctx| filesystem_permission_targets(ctx, &requests));
        let (check, decision) = AccessPermissionCheck::new(Ok(targets));
        let call = DurableCallSession::<FilesystemPermissionCheck, NotCancellable>::start_context_with_options(
            &self.shared,
            |ctx| ctx.durable_ctx_mut(),
            function_type,
            AccessClaimOptions { permission_check: Some(check), ..Default::default() },
            async |_| Ok(request.clone()),
        )
        .await?;
        let denied = match decision.await? {
            Some(Err(denial)) => Some(FilesystemPermissionCheck::denied(&request, &denial)),
            _ => None,
        };
        let anchor = call.start_index();
        let history = match (call.is_live(), call.is_persisted()) {
            (true, true) => EffectHistory::Live,
            (true, false) => EffectHistory::Unpersisted,
            (false, _) => EffectHistory::Recorded,
        };
        let allowed = HostResponsePermissionCheck { result: Ok(()) };
        let response = if call.is_live() {
            call.complete(&mut self.shared, denied.unwrap_or(allowed))
                .await?
        } else {
            match call.replay_context(&mut self.shared).await? {
                CallReplayOutcome::Replayed(response) => response,
                CallReplayOutcome::Incomplete(call) => {
                    call.complete(&mut self.shared, allowed).await?
                }
            }
        };
        if let Err(denial) = response.result {
            return Err(WorkerExecutorError::permission_denied(denial).into());
        }
        let target = preopen.with_node(|node| match node {
            OpenNode::Directory(directory) => Ok(PathTarget::at(directory, path)),
            _ => anyhow::bail!("sandbox preopen is not a directory"),
        })?;
        let (generation, order) = self.shared.with_ctx(|ctx| {
            (
                ctx.filesystem_generation_handle(),
                ctx.filesystem_order(EffectRelease::InStoreHoldingCall),
            )
        });
        // Permission is replayed, but the file effect runs again at its recorded ordering
        // point to rebuild the sandbox generation.
        order
            .run(anchor, 0, history, async move {
                let opened =
                    run_agent_filesystem_call(fs::open(&generation, target, options)).await?;
                let OpenNode::File(file) = opened.node else {
                    anyhow::bail!("sandbox path is not a file");
                };
                effect(generation, file).await
            })
            .await?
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
    pub cancellation: Option<tokio_util::sync::CancellationToken>,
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

struct NativeToolCancellationObserver(tokio_util::sync::CancellationToken);

fn cancellation_handle(
    token: Option<tokio_util::sync::CancellationToken>,
) -> golem_native_tool::NativeToolCancellation {
    token.map_or_else(
        golem_native_tool::NativeToolCancellation::unavailable,
        |token| {
            golem_native_tool::NativeToolCancellation::from_observer(
                NativeToolCancellationObserver(token),
            )
        },
    )
}

impl golem_native_tool::NativeToolCancellationObserver for NativeToolCancellationObserver {
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    fn cancelled(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.0.cancelled())
    }
}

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
                    cancellation: cancellation_handle(invocation.cancellation),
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

#[cfg(test)]
mod tests;

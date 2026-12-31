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

use super::StreamError;
use super::ToolAccess;
use super::{
    Accessor, Arc, AsContextMut, AttachmentConsumer, AttachmentController, AttachmentMemory,
    AttachmentObserver, AttachmentStreamProducer, ByteStreamFailure, Cancellable,
    DurableCallSession, DurableFunctionType, DurableInputEndpoint, DurableInputProducer,
    DurableWorkerCtx, GolemToolResponseSecretHoldAdmission, HasActiveAgents, HasSelf, HasWorker,
    HostRequestGolemToolResponseSecretHoldAdmission,
    HostResponseGolemToolResponseSecretHoldAdmission, NativeToolOutput, NativeToolStdin, OnceLock,
    Pin, Poll, Resource, SerializableToolError, SerializableToolRpcError, Source, StoreContextMut,
    StreamConsumer, StreamReader, StreamResult, TaskContext, ToolBodyStdin, ToolCallStdin,
    ToolInvokeResponse, ToolOutputEntry, ToolOutputWriterEntry, ToolStdinEntry,
    ToolStdinStreamConsumer, ToolStdinStreamItem, ToolStdinStreamPumpTask, WorkerCtx,
    WorkerExecutorError, attachment_pair, authorize_live_permissions_at_serialized_access_with,
    discard_producer, durability, input, mpsc, oneshot, secret_hold_targets_for_value,
};
use crate::worker::tool_result_contracts::ToolContractUse;
use golem_common::model::oplog::ToolResultContract;
use golem_common::model::oplog::payload::types::RecordedSecretHoldValue;

impl<Ctx: WorkerCtx> ToolStdinStreamPumpTask<Ctx> {
    pub(super) fn spawn<U: Send + 'static>(
        self,
        access: &mut wasmtime::component::Access<'_, U, HasSelf<DurableWorkerCtx<Ctx>>>,
    ) -> wasmtime::Result<()> {
        let ctx = access.get();
        if let Some(scope) = &ctx.tool_frontends {
            let recording = scope.recording();
            let cutoff = scope.cutoff();
            ctx.public_state.worker().tasks.spawn(async move {
                let _recording = recording;
                self.run(Some(cutoff)).await;
            });
        } else {
            access.spawn(async move |_| {
                self.run(None).await;
                Ok(())
            })?;
        }
        Ok(())
    }

    async fn run(mut self, cutoff: Option<tokio_util::sync::CancellationToken>) {
        loop {
            let item = tokio::select! {
                biased;
                _ = async {
                    match &cutoff {
                        Some(cutoff) => cutoff.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Successful sends transferred these items to host ownership.
                    // Freeze new admissions, then finish that accepted prefix.
                    self.items.close();
                    self.items.recv().await
                },
                item = self.items.recv() => item,
            };
            let Some(ToolStdinStreamItem { item, acknowledged }) = item else {
                break;
            };
            let terminal = item.is_err();
            let result = match item {
                Ok(bytes) if bytes.is_empty() => Ok(()),
                Ok(bytes) => self.producer.write(bytes).await,
                Err(reason) => self.producer.fail(reason),
            };
            if result.is_err() {
                return;
            }
            let _ = acknowledged.send(());
            if terminal {
                return;
            }
        }
        finish_stdin_source(
            &self.producer,
            self.source_cancel
                .as_ref()
                .and_then(|terminal| terminal.get()),
        );
    }
}

fn finish_stdin_source(
    producer: &super::attachment::AttachmentProducer,
    failure: Option<&StreamError>,
) {
    let _ = match failure {
        Some(StreamError::Cancelled) => producer.fail(ByteStreamFailure::Cancelled),
        Some(StreamError::Abandoned) => producer.fail(ByteStreamFailure::Abandoned),
        Some(StreamError::ResourceExhausted(_)) => {
            producer.fail(ByteStreamFailure::ResourceExhausted)
        }
        Some(StreamError::Trapped(message) | StreamError::Interrupted(message)) => {
            producer.fail(ByteStreamFailure::Failed(message.clone()))
        }
        Some(StreamError::Failed(value)) => {
            producer.fail(ByteStreamFailure::Failed(format!("{value:?}")))
        }
        None => producer.finish(),
    };
}

impl ToolStdinEntry {
    pub(crate) fn controller(&self) -> AttachmentController {
        self.consumer.controller()
    }

    pub(crate) fn into_stream_producer(self) -> AttachmentStreamProducer {
        self.consumer.into_stream_producer()
    }

    pub(super) fn into_native<Ctx: WorkerCtx>(
        self,
        ctx: &DurableWorkerCtx<Ctx>,
        tasks: crate::worker::tasks::NativeReconstructionSpawner,
    ) -> anyhow::Result<NativeToolStdin> {
        Ok(NativeToolStdin {
            controller: self.consumer.controller(),
            input: input::NativeAttachmentInput::new(self.consumer, ctx)?,
            tasks,
        })
    }
}

impl ToolBodyStdin {
    pub(super) fn controller(&self) -> Option<AttachmentController> {
        match self {
            Self::Attachment(stdin) => Some(stdin.controller()),
            Self::Durable(_) => None,
        }
    }
}

impl ToolStdinStreamConsumer {
    pub(super) fn new(
        items: mpsc::UnboundedSender<ToolStdinStreamItem>,
        observer: AttachmentObserver,
    ) -> Self {
        Self {
            items: Some(items),
            pending_acknowledgement: None,
            attachment_closed: Box::pin(async move { observer.wait_terminal().await }),
        }
    }
}

impl<D> StreamConsumer<D> for ToolStdinStreamConsumer {
    type Item = Result<Vec<u8>, ByteStreamFailure>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, D>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if self.attachment_closed.as_mut().poll(cx).is_ready() {
            self.items.take();
            return Poll::Ready(Ok(StreamResult::Dropped));
        }

        if let Some(acknowledged) = &mut self.pending_acknowledgement {
            match Pin::new(acknowledged).poll(cx) {
                Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(())) => self.pending_acknowledgement = None,
                Poll::Ready(Err(_)) => {
                    self.items.take();
                    return Poll::Ready(Ok(StreamResult::Dropped));
                }
            }
        }

        if finish {
            return Poll::Ready(Ok(StreamResult::Cancelled));
        }

        if source.remaining(store.as_context_mut()) == 0 {
            return Poll::Ready(Ok(StreamResult::Completed));
        }

        let mut received = Vec::with_capacity(1);
        source.read(store.as_context_mut(), &mut received)?;
        let item = received
            .pop()
            .expect("a non-empty tool stdin source did not produce an item");
        let (acknowledged, acknowledgement) = oneshot::channel();
        let Some(items) = &self.items else {
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        if items
            .send(ToolStdinStreamItem { item, acknowledged })
            .is_err()
        {
            self.items.take();
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        self.pending_acknowledgement = Some(acknowledgement);
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

impl ToolOutputEntry {
    pub(crate) fn into_writer(mut self) -> ToolOutputWriterEntry {
        ToolOutputWriterEntry {
            producer: self
                .producer
                .take()
                .expect("output target already consumed"),
            completion_only: self.completion_only,
        }
    }
}

impl Drop for ToolOutputEntry {
    fn drop(&mut self) {
        if let Some(producer) = &self.producer {
            let _ = producer.abandon_unconfigured();
        }
    }
}

impl ToolOutputWriterEntry {
    pub(crate) fn discard(memory: AttachmentMemory) -> Self {
        Self {
            producer: discard_producer(memory),
            completion_only: false,
        }
    }

    pub(crate) fn controller(&self) -> AttachmentController {
        self.producer.controller()
    }

    pub(super) fn completion_only(&self) -> bool {
        self.completion_only
    }

    pub(super) fn native_writer(
        &self,
        tasks: crate::worker::tasks::NativeReconstructionSpawner,
    ) -> NativeToolOutput {
        NativeToolOutput {
            writer: self.producer.writer(),
            tasks,
        }
    }
}

pub(super) fn materialize_output_writer(
    output: Option<ToolOutputEntry>,
    discard: bool,
    memory: impl FnOnce() -> AttachmentMemory,
) -> Option<ToolOutputWriterEntry> {
    output
        .map(ToolOutputEntry::into_writer)
        .or_else(|| discard.then(|| ToolOutputWriterEntry::discard(memory())))
}

pub(super) fn native_output_handles(
    stdout: Option<&ToolOutputWriterEntry>,
    stderr: Option<&ToolOutputWriterEntry>,
    tasks: &crate::worker::tasks::NativeReconstructionSpawner,
) -> (Option<NativeToolOutput>, Option<NativeToolOutput>) {
    (
        stdout.map(|output| output.native_writer(tasks.clone())),
        stderr.map(|output| output.native_writer(tasks.clone())),
    )
}

pub async fn admit_tool_response_secret_holds<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    response: ToolInvokeResponse,
    invocation_id: crate::durable_host::concurrent::InvocationIdSource,
    parent_start_index: Option<golem_common::model::oplog::OplogIndex>,
) -> anyhow::Result<ToolInvokeResponse> {
    admit_tool_response_secret_holds_owned(
        accessor,
        response,
        invocation_id,
        parent_start_index,
        None,
    )
    .await
}

pub(super) async fn admit_tool_response_secret_holds_owned<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    response: ToolInvokeResponse,
    invocation_id: crate::durable_host::concurrent::InvocationIdSource,
    parent_start_index: Option<golem_common::model::oplog::OplogIndex>,
    owner: Option<(&super::execution::ToolResultCall, bool)>,
) -> anyhow::Result<ToolInvokeResponse> {
    let (value, declared) = match &response {
        Ok(result) => (result.result.as_deref(), true),
        Err(SerializableToolRpcError::RemoteToolError(error)) => match error.as_ref() {
            SerializableToolError::CustomError(value) => (Some(&value.payload), false),
            _ => (None, false),
        },
        _ => (None, false),
    };
    let Some(value) = value else {
        return Ok(response);
    };
    if crate::durable_host::secrets::secret_entries_for_value(value.value())?.is_empty() {
        return Ok(response);
    }

    let request = HostRequestGolemToolResponseSecretHoldAdmission {
        value: if declared {
            RecordedSecretHoldValue::Success(value.value().clone())
        } else {
            RecordedSecretHoldValue::CustomError(Box::new(value.clone()))
        },
    };
    let tool_contract = if declared {
        let contracts = accessor.with_tool(|mut access| {
            let worker = access.get().public_state.worker();
            worker.tool_result_contracts().clone()
        });
        let contract = ToolResultContract {
            result: Some(value.graph().clone()),
        };
        Some(ToolContractUse::new(contracts, contract))
    } else {
        None
    };
    let options = crate::durable_host::concurrent::AccessClaimOptions {
        tool_contract: tool_contract.clone(),
        invocation_id,
        parent_start_index,
        incomplete_repair_authorized_by_scope: parent_start_index.is_some(),
        ..Default::default()
    };
    let live_action = async || {
        let (environments, environment_id) = accessor.with_tool(|mut access| {
            let ctx = access.get();
            (
                ctx.state.environment_state_service.clone(),
                ctx.owner_environment_identity().environment_id,
            )
        });
        let (targets, bypass) = match secret_hold_targets_for_value(
            environments.as_ref(),
            environment_id,
            value.value(),
        )
        .await
        {
            Ok(targets) => targets,
            Err(WorkerExecutorError::PermissionDenied { .. }) => {
                return Ok(HostResponseGolemToolResponseSecretHoldAdmission { admitted: false });
            }
            Err(error) => return Err(error.into()),
        };
        Ok::<_, anyhow::Error>(HostResponseGolemToolResponseSecretHoldAdmission {
            admitted: authorize_live_permissions_at_serialized_access_with(
                accessor,
                accessor.getter(),
                &targets,
                bypass,
            )
            .await?
            .is_ok(),
        })
    };
    let admission = if let (Some((owner, completed)), Some(guest)) =
        (owner, accessor.guest_accessor())
    {
        DurableCallSession::<GolemToolResponseSecretHoldAdmission, Cancellable>::invoke_host_internal_access(
            guest,
            accessor.getter(),
            owner.host_internal_owner(),
            completed,
            request,
            tool_contract,
            DurableFunctionType::ReadLocal,
            live_action,
        ).await?
    } else if let Some(guest) = accessor.guest_accessor() {
        DurableCallSession::<GolemToolResponseSecretHoldAdmission, Cancellable>::invoke_access_with_options(
            guest, accessor.getter(), request, DurableFunctionType::ReadLocal, options, live_action,
        ).await?
    } else {
        DurableCallSession::<GolemToolResponseSecretHoldAdmission, Cancellable>::invoke_context_with_options(
            accessor, accessor.getter(), request, DurableFunctionType::ReadLocal, options, live_action,
        ).await?
    };
    if admission.admitted {
        Ok(response)
    } else {
        Ok(Err(SerializableToolRpcError::Denied(
            "permission denied".to_string(),
        )))
    }
}

pub fn close_stdin<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    stdin: Option<ToolCallStdin>,
) -> anyhow::Result<()> {
    match stdin {
        Some(ToolCallStdin::Attachment(stdin)) => {
            accessor.with_tool(|mut access| access.get().table().delete(stdin).map(|_| ()))?;
        }
        // The end of the call's session cancels the durable stdin that nobody read.
        Some(ToolCallStdin::Durable(_)) | None => {}
    }
    Ok(())
}

pub fn reject_output<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    output: Option<Resource<ToolOutputEntry>>,
) -> anyhow::Result<()> {
    if let Some(output) = output {
        accessor.with_tool(|mut access| {
            let ctx = access.get();
            let mut output = ctx.table().delete(output)?;
            durability::dispose_producer(
                ctx,
                output
                    .producer
                    .take()
                    .expect("output target already consumed"),
                ByteStreamFailure::Failed("tool invocation rejected".to_string()),
                true,
            )
        })?;
    }
    Ok(())
}

pub(super) fn cleanup_tool_endpoints(
    error: anyhow::Error,
    cleanup_stdin: impl FnOnce() -> anyhow::Result<()>,
    cleanup_stdout: impl FnOnce() -> anyhow::Result<()>,
    cleanup_stderr: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Error {
    let mut cleanup_failures = Vec::new();
    if let Err(cleanup) = cleanup_stdin() {
        cleanup_failures.push(format!("stdin cleanup failed: {cleanup}"));
    }
    if let Err(cleanup) = cleanup_stdout() {
        cleanup_failures.push(format!("stdout cleanup failed: {cleanup}"));
    }
    if let Err(cleanup) = cleanup_stderr() {
        cleanup_failures.push(format!("stderr cleanup failed: {cleanup}"));
    }
    if cleanup_failures.is_empty() {
        error
    } else {
        error.context(cleanup_failures.join("; "))
    }
}

pub fn cleanup_failed_tool_dispatch<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    stdin: Option<u32>,
    stdout: Option<u32>,
    stderr: Option<u32>,
    error: anyhow::Error,
) -> anyhow::Error {
    cleanup_tool_endpoints(
        error,
        || {
            close_stdin(
                accessor,
                stdin.map(|rep| ToolCallStdin::Attachment(Resource::new_own(rep))),
            )
        },
        || reject_output(accessor, stdout.map(Resource::new_own)),
        || reject_output(accessor, stderr.map(Resource::new_own)),
    )
}

/// Owns table endpoints while admission can suspend. Dropping the sender wakes a Store task;
/// cleanup must not call `Accessor::with` from the cancelled import's destructor.
pub(super) struct ToolAdmissionEndpoints(oneshot::Sender<()>);

impl ToolAdmissionEndpoints {
    pub(super) fn new<U: Send + 'static, Ctx: WorkerCtx>(
        accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        stdin: Option<u32>,
        stdout: Option<u32>,
        stderr: Option<u32>,
    ) -> anyhow::Result<Self> {
        let (transferred, aborted) = oneshot::channel();
        let captured = accessor.with_tool(|mut access| access.get().attribution.capture());
        accessor
            .spawn(async move |accessor| {
                captured
                    .run(async move {
                        if aborted.await.is_err() {
                            // Attempt every cleanup even when an earlier endpoint is invalid.
                            let stdin = close_stdin(
                                accessor,
                                stdin.map(|rep| ToolCallStdin::Attachment(Resource::new_own(rep))),
                            );
                            let stdout = reject_output(accessor, stdout.map(Resource::new_own));
                            let stderr = reject_output(accessor, stderr.map(Resource::new_own));
                            stdin.map_err(wasmtime::Error::from_anyhow)?;
                            stdout.map_err(wasmtime::Error::from_anyhow)?;
                            stderr.map_err(wasmtime::Error::from_anyhow)?;
                        }
                        Ok(())
                    })
                    .await
            })
            .map_err(|error| {
                cleanup_failed_tool_dispatch(accessor, stdin, stdout, stderr, error.into())
            })?;
        Ok(Self(transferred))
    }

    /// The resumed caller now closes rejected endpoints or synchronously transfers accepted
    /// endpoints into execution before that function's first await.
    pub(super) fn disarm(self) {
        let _ = self.0.send(());
    }
}

/// Decoding removes input resources from the table before admission suspends. Stream cells
/// remain affine, so aborting admission can cancel only endpoints not already transferred.
pub(super) struct ToolAdmissionInput {
    streams: Vec<golem_schema::schema::SchemaValueStream>,
    sink: mpsc::UnboundedSender<crate::durable_host::concurrent::DropEvent>,
    teardown: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl ToolAdmissionInput {
    pub(super) fn new<Ctx: WorkerCtx>(
        accessor: &impl ToolAccess<Ctx>,
        input: Option<&super::ModelTypedSchemaValue>,
    ) -> Self {
        use golem_common::schema::SchemaValue;
        use golem_common::schema::schema_value::ResultValuePayload;

        let mut streams = Vec::new();
        let mut pending = input
            .map(|input| input.value())
            .into_iter()
            .collect::<Vec<_>>();
        while let Some(value) = pending.pop() {
            match value {
                SchemaValue::Stream(stream) => streams.push(stream.clone()),
                SchemaValue::Record { fields } => pending.extend(fields),
                SchemaValue::Tuple { elements }
                | SchemaValue::List { elements }
                | SchemaValue::FixedList { elements } => pending.extend(elements),
                SchemaValue::Map { entries } => {
                    for (key, value) in entries {
                        pending.extend([key, value]);
                    }
                }
                SchemaValue::Variant(value) => pending.extend(value.payload.as_deref()),
                SchemaValue::Option { inner } => pending.extend(inner.as_deref()),
                SchemaValue::Result(ResultValuePayload::Ok { value })
                | SchemaValue::Result(ResultValuePayload::Err { value }) => {
                    pending.extend(value.as_deref());
                }
                SchemaValue::Union(value) => pending.push(&value.body),
                _ => {}
            }
        }
        let (sink, teardown) = accessor.with_tool(|mut access| {
            let ctx = access.get();
            (
                ctx.state
                    .dropped_call_event_sender()
                    .expect("dropped-call event sender is always available"),
                ctx.stream_runtime_teardown_probe(),
            )
        });
        Self {
            streams,
            sink,
            teardown,
        }
    }

    pub(super) fn disarm(mut self) {
        self.streams.clear();
    }
}

impl Drop for ToolAdmissionInput {
    fn drop(&mut self) {
        for stream in self.streams.drain(..) {
            DurableInputProducer::drop_unread(
                stream.clone(),
                self.sink.clone(),
                self.teardown.clone(),
            );
            if let Ok(endpoint) = stream
                .take_host_endpoint::<crate::durable_host::stream_transport::LiveStreamEndpoint>()
            {
                drop(endpoint);
            }
        }
    }
}

pub(super) fn create_underlying_stdin<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    source: StreamReader<Result<Vec<u8>, ByteStreamFailure>>,
) -> anyhow::Result<Resource<ToolStdinEntry>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    accessor.with(|mut access| {
        let ctx = access.get();
        let memory = AttachmentMemory::for_store(
            ctx.public_state.worker().active_agents(),
            ctx.state.is_live(),
        );
        let max_attachment_bytes = ctx.state.config.limits.max_tool_attachment_bytes;
        let (producer, consumer, observer) = attachment_pair(max_attachment_bytes, memory);
        let stdin = ctx.table().push(ToolStdinEntry { consumer })?;
        let (items, received) = mpsc::unbounded_channel();
        if let Err(error) = source.pipe(&mut access, ToolStdinStreamConsumer::new(items, observer))
        {
            return Err(cleanup_tool_endpoints(
                error.into(),
                || {
                    access.get().table().delete(stdin)?;
                    Ok(())
                },
                || Ok(()),
                || Ok(()),
            ));
        }
        let task = ToolStdinStreamPumpTask::<Ctx> {
            producer,
            items: received,
            source_cancel: None,
            _ctx: std::marker::PhantomData,
        };
        task.spawn(&mut access)?;
        Ok(stdin)
    })
}

/// Feeds the durable stdin of a call that a client started into an attachment for a native
/// body. The host reads the durable input; dropping the reader cancels it for the client.
pub fn create_native_underlying_stdin<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    endpoint: DurableInputEndpoint,
) -> anyhow::Result<Resource<ToolStdinEntry>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let (stdin, pump) = prepare_host_underlying_stdin(accessor, endpoint)?;
    let captured = accessor.with_tool(|mut access| access.get().attribution.capture());
    if let Err(error) = accessor.spawn(async move |accessor| captured.run(pump.run(accessor)).await)
    {
        return Err(cleanup_tool_endpoints(
            error.into(),
            || close_stdin(accessor, Some(ToolCallStdin::Attachment(stdin))),
            || Ok(()),
            || Ok(()),
        ));
    }
    Ok(stdin)
}

pub fn create_host_underlying_stdin<Ctx: WorkerCtx>(
    accessor: &super::access::NativeToolAccess<Ctx>,
    endpoint: DurableInputEndpoint,
) -> anyhow::Result<Resource<ToolStdinEntry>> {
    let (stdin, pump) = prepare_host_underlying_stdin(accessor, endpoint)?;
    if let Err(error) =
        accessor.spawn_attributed(move |access| async move { pump.run(&access).await })
    {
        return Err(cleanup_tool_endpoints(
            error.into(),
            || close_stdin(accessor, Some(ToolCallStdin::Attachment(stdin))),
            || Ok(()),
            || Ok(()),
        ));
    }
    Ok(stdin)
}

struct HostStdinPump {
    input: DurableInputProducer,
    producer: super::attachment::AttachmentProducer,
    observer: AttachmentObserver,
    source_cancel: Arc<OnceLock<StreamError>>,
}

trait HostStdinReceive: Send {
    fn receive(
        &mut self,
        finish: bool,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<Vec<u8>>>> + Send;
}

struct DurableHostStdinReceive<'a, Ctx: WorkerCtx, A: ToolAccess<Ctx>> {
    input: &'a mut DurableInputProducer,
    accessor: &'a A,
    _ctx: std::marker::PhantomData<fn() -> Ctx>,
}

impl<Ctx: WorkerCtx, A: ToolAccess<Ctx>> HostStdinReceive for DurableHostStdinReceive<'_, Ctx, A> {
    fn receive(
        &mut self,
        finish: bool,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<Vec<u8>>>> + Send {
        self.input.receive_host_chunk(
            self.accessor,
            self.accessor.getter(),
            |task| self.accessor.spawn_input_task(task),
            finish,
        )
    }
}

impl HostStdinPump {
    async fn run<Ctx: WorkerCtx>(
        mut self,
        accessor: &impl ToolAccess<Ctx>,
    ) -> wasmtime::Result<()> {
        pump_host_stdin(
            &self.producer,
            &self.observer,
            &self.source_cancel,
            &mut DurableHostStdinReceive {
                input: &mut self.input,
                accessor,
                _ctx: std::marker::PhantomData,
            },
        )
        .await
        .map_err(wasmtime::Error::from_anyhow)
    }
}

/// A write must finish before another durable observation is admitted. A reader drop
/// cancels the durable source; an owner fence leaves it available for reconstruction.
async fn pump_host_stdin(
    producer: &super::attachment::AttachmentProducer,
    observer: &AttachmentObserver,
    source_cancel: &OnceLock<StreamError>,
    receive: &mut impl HostStdinReceive,
) -> anyhow::Result<()> {
    loop {
        let next = tokio::select! {
            biased;
            _ = observer.wait_terminal() => {
                if !observer.owner_fenced() {
                    receive.receive(true).await?;
                }
                return Ok(());
            }
            item = receive.receive(false) => item?,
        };
        let Some(bytes) = next else {
            finish_stdin_source(producer, source_cancel.get());
            return Ok(());
        };
        if producer.write(bytes).await.is_err() {
            if !observer.owner_fenced() {
                receive.receive(true).await?;
            }
            return Ok(());
        }
    }
}

fn prepare_host_underlying_stdin<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    endpoint: DurableInputEndpoint,
) -> anyhow::Result<(Resource<ToolStdinEntry>, HostStdinPump)> {
    accessor.with_tool(|mut access| {
        let source_cancel = Arc::new(OnceLock::new());
        let ctx = access.get();
        let memory = AttachmentMemory::for_store(
            ctx.public_state.worker().active_agents(),
            ctx.state.is_live(),
        );
        let max_attachment_bytes = ctx.state.config.limits.max_tool_attachment_bytes;
        let (producer, consumer, observer) = attachment_pair(max_attachment_bytes, memory);
        let runtime_teardown = ctx.stream_runtime_teardown_probe();
        let input_attachment = observer.clone();
        let input = DurableInputProducer::new(endpoint)
            .with_drop_cleanup(
                ctx.state
                    .dropped_call_event_sender()
                    .expect("dropped-call event sender is always available"),
                Arc::new(move || runtime_teardown() || input_attachment.owner_fenced()),
            )
            .with_producer_cancel_observer(source_cancel.clone());
        let stdin = ctx.table().push(ToolStdinEntry { consumer })?;
        Ok((
            stdin,
            HostStdinPump {
                input,
                producer,
                observer,
                source_cancel,
            },
        ))
    })
}

pub fn create_output_attachment<Ctx: WorkerCtx>(
    accessor: &impl ToolAccess<Ctx>,
    completion_only: bool,
) -> anyhow::Result<(Resource<ToolOutputEntry>, AttachmentConsumer)> {
    accessor.with_tool(|mut access| {
        let ctx = access.get();
        let memory = AttachmentMemory::for_store(
            ctx.public_state.worker().active_agents(),
            ctx.state.is_live(),
        );
        let (producer, consumer, _) =
            attachment_pair(ctx.state.config.limits.max_tool_attachment_bytes, memory);
        let target = ctx.table().push(ToolOutputEntry {
            producer: Some(producer),
            completion_only,
        })?;
        Ok((target, consumer))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::tool::attachment::AttachmentRead;
    use crate::workerctx::default::Context;
    use test_r::test;

    #[derive(Default)]
    struct HostInput {
        observations: std::sync::atomic::AtomicUsize,
        cancelled: std::sync::atomic::AtomicBool,
        end: bool,
        pending: bool,
    }

    impl HostStdinReceive for &HostInput {
        async fn receive(&mut self, finish: bool) -> anyhow::Result<Option<Vec<u8>>> {
            if finish {
                self.cancelled
                    .store(true, std::sync::atomic::Ordering::Release);
                return Ok(None);
            }
            self.observations
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if self.pending {
                std::future::pending::<()>().await;
            }
            Ok((!self.end).then(|| b"abcd".to_vec()))
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn host_stdin_backpressure_stops_observations_and_reader_drop_cancels_source() {
        let (producer, consumer, observer) = attachment_pair(4, AttachmentMemory::inert());
        producer.configure_live();
        let input = HostInput::default();
        let observations = &input.observations;
        let cancelled = &input.cancelled;
        let source_cancel = OnceLock::new();
        let mut source = &input;
        let pump = pump_host_stdin(&producer, &observer, &source_cancel, &mut source);
        tokio::pin!(pump);
        assert!(futures::poll!(&mut pump).is_pending());
        assert_eq!(observations.load(std::sync::atomic::Ordering::Acquire), 2);
        assert!(futures::poll!(&mut pump).is_pending());
        assert_eq!(observations.load(std::sync::atomic::Ordering::Acquire), 2);
        assert!(
            matches!(consumer.read_next().await, AttachmentRead::Item(Ok(bytes)) if bytes == b"abcd")
        );
        assert!(futures::poll!(&mut pump).is_pending());
        assert_eq!(observations.load(std::sync::atomic::Ordering::Acquire), 3);
        drop(consumer);
        pump.await.unwrap();
        assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(observations.load(std::sync::atomic::Ordering::Acquire), 3);
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn host_stdin_reader_drop_cancels_a_pending_receive() {
        for fenced in [false, true] {
            let (producer, consumer, observer) = attachment_pair(4, AttachmentMemory::inert());
            producer.configure_live();
            let controller = consumer.controller();
            let input = HostInput {
                pending: true,
                ..Default::default()
            };
            let source_cancel = OnceLock::new();
            let mut source = &input;
            let pump = pump_host_stdin(&producer, &observer, &source_cancel, &mut source);
            tokio::pin!(pump);
            assert!(futures::poll!(&mut pump).is_pending());
            if fenced {
                controller.fence_owner();
            }
            drop(consumer);
            pump.await.unwrap();
            assert_eq!(
                input.cancelled.load(std::sync::atomic::Ordering::Acquire),
                !fenced
            );
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn host_stdin_source_failure_is_not_published_as_success() {
        let (producer, consumer, observer) = attachment_pair(4, AttachmentMemory::inert());
        producer.configure_live();
        let source_cancel = OnceLock::new();
        source_cancel.set(StreamError::Cancelled).unwrap();
        let input = HostInput {
            end: true,
            ..Default::default()
        };
        pump_host_stdin(&producer, &observer, &source_cancel, &mut &input)
            .await
            .unwrap();
        assert!(matches!(
            consumer.read_next().await,
            AttachmentRead::Item(Err(ByteStreamFailure::Cancelled))
        ));
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn tool_return_bounds_copied_stdin_without_a_reader() {
        let (producer, consumer, observer) = attachment_pair(4, AttachmentMemory::inert());
        let controller = consumer.controller();
        let (items, received) = mpsc::unbounded_channel();
        let (first_ack, first) = oneshot::channel();
        let (second_ack, mut second) = oneshot::channel();
        for (bytes, acknowledged) in [(b"abcd".to_vec(), first_ack), (b"XYZ".to_vec(), second_ack)]
        {
            items
                .send(ToolStdinStreamItem {
                    item: Ok(bytes),
                    acknowledged,
                })
                .unwrap_or_else(|_| panic!("stdin queue closed"));
        }
        let task = ToolStdinStreamPumpTask::<Context> {
            producer,
            items: received,
            source_cancel: None,
            _ctx: std::marker::PhantomData,
        };
        let cutoff = tokio_util::sync::CancellationToken::new();
        let pump = task.run(Some(cutoff.clone()));
        tokio::pin!(pump);
        assert!(futures::poll!(&mut pump).is_pending());
        first.await.unwrap();
        assert!(futures::poll!(&mut second).is_pending());
        cutoff.cancel();
        assert!(futures::poll!(&mut pump).is_pending());
        assert!(controller.configure_completion());
        pump.await;
        assert!(second.await.is_err());
        assert!(items.is_closed());
        assert!(matches!(
            observer.wait_terminal().await,
            super::super::ByteStreamCloseCause::Failed(ByteStreamFailure::ResourceExhausted)
        ));
        assert!(controller.publish_completion());
        assert!(
            matches!(consumer.read_next().await, AttachmentRead::Item(Ok(bytes)) if bytes == b"abcd")
        );
        assert!(matches!(
            consumer.read_next().await,
            AttachmentRead::Item(Err(ByteStreamFailure::ResourceExhausted))
        ));
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn tool_return_drains_copied_stdin_and_closes_without_sender_drop() {
        for failed in [false, true] {
            let (producer, consumer, observer) = attachment_pair(4, AttachmentMemory::inert());
            producer.configure_live();
            let (items, received) = mpsc::unbounded_channel();
            let (first_ack, first) = oneshot::channel();
            let (second_ack, mut second) = oneshot::channel();
            items
                .send(ToolStdinStreamItem {
                    item: Ok(b"abcd".to_vec()),
                    acknowledged: first_ack,
                })
                .unwrap_or_else(|_| panic!("stdin queue closed"));
            items
                .send(ToolStdinStreamItem {
                    item: Ok(b"XYZ".to_vec()),
                    acknowledged: second_ack,
                })
                .unwrap_or_else(|_| panic!("stdin queue closed"));
            if failed {
                let (acknowledged, _) = oneshot::channel();
                items
                    .send(ToolStdinStreamItem {
                        item: Err(ByteStreamFailure::Failed("source failed".into())),
                        acknowledged,
                    })
                    .unwrap_or_else(|_| panic!("stdin queue closed"));
            }
            let task = ToolStdinStreamPumpTask::<Context> {
                producer,
                items: received,
                source_cancel: None,
                _ctx: std::marker::PhantomData,
            };
            let cutoff = tokio_util::sync::CancellationToken::new();
            let pump = task.run(Some(cutoff.clone()));
            tokio::pin!(pump);
            assert!(futures::poll!(&mut pump).is_pending());
            first.await.unwrap();
            assert!(futures::poll!(&mut second).is_pending());
            cutoff.cancel();
            assert!(
                matches!(consumer.read_next().await, AttachmentRead::Item(Ok(bytes)) if bytes == b"abcd")
            );
            pump.await;
            second.await.unwrap();
            assert!(
                items.is_closed(),
                "frozen sender clones must not keep the pump alive"
            );
            assert!(
                matches!(consumer.read_next().await, AttachmentRead::Item(Ok(bytes)) if bytes == b"XYZ")
            );
            if failed {
                assert!(
                    matches!(consumer.read_next().await, AttachmentRead::Item(Err(ByteStreamFailure::Failed(message))) if message == "stream producer failed")
                );
                assert!(
                    matches!(observer.wait_terminal().await, super::super::ByteStreamCloseCause::Failed(ByteStreamFailure::Failed(message)) if message == "stream producer failed")
                );
            } else {
                assert!(matches!(consumer.read_next().await, AttachmentRead::End));
                assert!(matches!(
                    observer.wait_terminal().await,
                    super::super::ByteStreamCloseCause::Finished
                ));
            }
        }
    }
}

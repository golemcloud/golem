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
use super::{
    Accessor, Arc, AsContextMut, AttachmentConsumer, AttachmentController, AttachmentMemory,
    AttachmentObserver, AttachmentStreamProducer, ByteStreamFailure, Cancellable,
    DurableByteInputProducer, DurableCallSession, DurableFunctionType, DurableInputEndpoint,
    DurableInputProducer, DurableWorkerCtx, GolemToolResponseSecretHoldAdmission, HasActiveAgents,
    HasSelf, HasWorker, HostRequestGolemToolResponseSecretHoldAdmission,
    HostResponseGolemToolResponseSecretHoldAdmission, NativeToolOutput, NativeToolStdin, OnceLock,
    Pin, Poll, Resource, SerializableToolError, SerializableToolRpcError, Source, StoreContextMut,
    StreamConsumer, StreamReader, StreamResult, TaskContext, ToolBodyStdin, ToolCallStdin,
    ToolInvokeResponse, ToolOutputEntry, ToolOutputWriterEntry, ToolStdinEntry,
    ToolStdinStreamConsumer, ToolStdinStreamItem, ToolStdinStreamPumpTask,
    UnderlyingToolStdinStreamConsumer, WorkerCtx, WorkerExecutorError, attachment_pair,
    authorize_live_permissions_at_serialized_access_with, discard_producer, durability, input,
    mpsc, oneshot, secret_hold_targets_for_value,
};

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
        let _ = match self
            .source_cancel
            .as_ref()
            .and_then(|terminal| terminal.get())
        {
            Some(StreamError::Cancelled) => self.producer.fail(ByteStreamFailure::Cancelled),
            Some(StreamError::Abandoned) => self.producer.fail(ByteStreamFailure::Abandoned),
            Some(StreamError::ResourceExhausted(_)) => {
                self.producer.fail(ByteStreamFailure::ResourceExhausted)
            }
            Some(StreamError::Trapped(message) | StreamError::Interrupted(message)) => self
                .producer
                .fail(ByteStreamFailure::Failed(message.clone())),
            Some(StreamError::Failed(value)) => self
                .producer
                .fail(ByteStreamFailure::Failed(format!("{value:?}"))),
            None => self.producer.finish(),
        };
    }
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

impl UnderlyingToolStdinStreamConsumer {
    pub(super) fn new(
        items: mpsc::UnboundedSender<ToolStdinStreamItem>,
        observer: AttachmentObserver,
        max_chunk_bytes: usize,
    ) -> Self {
        Self {
            items: Some(items),
            pending_acknowledgement: None,
            attachment_closed: Box::pin(async move { observer.wait_terminal().await }),
            max_chunk_bytes,
        }
    }
}

impl<D> StreamConsumer<D> for UnderlyingToolStdinStreamConsumer {
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, D>,
        source: Source<'_, Self::Item>,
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

        let mut source = source.as_direct(store.as_context_mut());
        let remaining = source.remaining();
        if remaining.is_empty() {
            return Poll::Ready(Ok(StreamResult::Completed));
        }

        let count = remaining.len().min(self.max_chunk_bytes.max(1));
        let received = remaining[..count].to_vec();
        source.mark_read(count);
        let (acknowledged, acknowledgement) = oneshot::channel();
        let Some(items) = &self.items else {
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        if items
            .send(ToolStdinStreamItem {
                item: Ok(received),
                acknowledged,
            })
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

pub(super) async fn admit_tool_response_secret_holds<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    response: ToolInvokeResponse,
    invocation_id: crate::durable_host::concurrent::InvocationIdSource,
    parent_start_index: Option<golem_common::model::oplog::OplogIndex>,
) -> anyhow::Result<ToolInvokeResponse>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    let value = match &response {
        Ok(result) => result.result.as_deref(),
        Err(SerializableToolRpcError::RemoteToolError(error)) => match error.as_ref() {
            SerializableToolError::CustomError(value) => Some(&value.payload),
            _ => None,
        },
        _ => None,
    };
    let Some(value) = value else {
        return Ok(response);
    };
    if crate::durable_host::secrets::secret_entries_for_value(value.value())?.is_empty() {
        return Ok(response);
    }

    let request = HostRequestGolemToolResponseSecretHoldAdmission {
        value: value.clone(),
    };
    let admission =
        DurableCallSession::<GolemToolResponseSecretHoldAdmission, Cancellable>::invoke_access_with_options(
            accessor,
            accessor.getter(),
            request,
            DurableFunctionType::ReadLocal,
            crate::durable_host::concurrent::AccessClaimOptions {
                invocation_id,
                parent_start_index,
                incomplete_repair_authorized_by_scope: parent_start_index.is_some(),
                ..Default::default()
            },
            async || {
                let (environments, environment_id) = accessor.with(|mut access| {
                    let ctx = access.get();
                    (ctx.state.environment_state_service.clone(), ctx.owner_component_metadata().environment_id)
                });
                let (targets, bypass) = match secret_hold_targets_for_value(environments.as_ref(), environment_id, value.value()).await {
                    Ok(targets) => targets,
                    Err(WorkerExecutorError::PermissionDenied { .. }) => return Ok(HostResponseGolemToolResponseSecretHoldAdmission { admitted: false }),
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
            },
        )
        .await?;
    if admission.admitted {
        Ok(response)
    } else {
        Ok(Err(SerializableToolRpcError::Denied(
            "permission denied".to_string(),
        )))
    }
}

pub(super) fn close_stdin<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    stdin: Option<ToolCallStdin>,
) -> anyhow::Result<()>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    match stdin {
        Some(ToolCallStdin::Attachment(stdin)) => {
            accessor.with(|mut access| access.get().table().delete(stdin).map(|_| ()))?;
        }
        // The end of the call's session cancels the durable stdin that nobody read.
        Some(ToolCallStdin::Durable(_)) | None => {}
    }
    Ok(())
}

pub(super) fn reject_output<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    output: Option<Resource<ToolOutputEntry>>,
) -> anyhow::Result<()>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
    if let Some(output) = output {
        accessor.with(|mut access| {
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

pub(super) fn cleanup_failed_tool_dispatch<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    stdin: Option<u32>,
    stdout: Option<u32>,
    stderr: Option<u32>,
    error: anyhow::Error,
) -> anyhow::Error
where
    U: Send + 'static,
    Ctx: WorkerCtx,
{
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
pub(super) fn create_native_underlying_stdin<Ctx>(
    accessor: &Accessor<Ctx, HasSelf<DurableWorkerCtx<Ctx>>>,
    endpoint: DurableInputEndpoint,
) -> anyhow::Result<Resource<ToolStdinEntry>>
where
    Ctx: WorkerCtx,
{
    accessor.with(|mut access| {
        let source_cancel = Arc::new(OnceLock::new());
        let ctx = access.get();
        let producer = DurableByteInputProducer(
            DurableInputProducer::new(endpoint)
                .with_drop_cleanup(
                    ctx.state
                        .dropped_call_event_sender()
                        .expect("dropped-call event sender is always available"),
                    ctx.stream_runtime_teardown_probe(),
                )
                .with_producer_cancel_observer(source_cancel.clone()),
        );
        let producer =
            crate::durable_host::attribution::Attributed::new(ctx.attribution.clone(), producer);
        let source = StreamReader::new(&mut access, producer)?;
        let ctx = access.get();
        let memory = AttachmentMemory::for_store(
            ctx.public_state.worker().active_agents(),
            ctx.state.is_live(),
        );
        let max_attachment_bytes = ctx.state.config.limits.max_tool_attachment_bytes;
        let (producer, consumer, observer) = attachment_pair(max_attachment_bytes, memory);
        let stdin = ctx.table().push(ToolStdinEntry { consumer })?;
        let (items, received) = mpsc::unbounded_channel();
        if let Err(error) = source.pipe(
            &mut access,
            UnderlyingToolStdinStreamConsumer::new(items, observer, max_attachment_bytes),
        ) {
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
            source_cancel: Some(source_cancel),
            _ctx: std::marker::PhantomData,
        };
        task.spawn(&mut access)?;
        Ok(stdin)
    })
}

pub(super) fn create_output_attachment<U, Ctx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    completion_only: bool,
) -> anyhow::Result<(Resource<ToolOutputEntry>, AttachmentConsumer)>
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
